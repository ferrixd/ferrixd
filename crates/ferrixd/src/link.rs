//! S2S link transport.
//!
//! Establishes authenticated TLS links (certificate-fingerprint pinning +
//! `PASS`/`SERVER` handshake), then runs a full-duplex link: a writer task
//! drains a mailbox to the peer, while the read loop applies inbound network
//! state — user introductions ([`LinkMessage::Uid`]), quits, and relayed
//! messages ([`LinkMessage::UserMessage`]). On link-up we burst our local users
//! to the peer; local user register/quit events are propagated by
//! [`crate::state::Server`].

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use ferrix_protocol::{Limits, Message};
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_util::codec::{FramedRead, FramedWrite};
use tracing::{debug, info, warn};

use crate::codec::IrcCodec;
use crate::config::{HostPort, LinkConfig, LinkProtocol, PinMatch};
use crate::s2s::LinkMessage;
use crate::state::{
    BurstOutcome, LINK_ROOM_LINES, LinkHandle, MemberPrefix, RemoteServer, RemoteUser, Server,
    now_unix,
};
use crate::ts6::{self, Ts6In, UidMapper};
use crate::wire::Line;

#[cfg(test)]
#[path = "link_order.rs"]
mod link_order;

const LINK_MAX_LINE: usize = crate::state::LINK_LINE_LIMIT;

/// Parse budgets for link lines. A relayed line carries a client's whole
/// tag budget in its trailing parameter (`STAGMSG`: call signalling with an
/// SDP chunk) or a call's state as JSON, so the 512-byte client body limit
/// would silently drop it; the link's own line cap bounds it instead.
const LINK_LIMITS: Limits = Limits {
    max_tag_bytes: Limits::IRCV3_TAG_BYTES,
    max_body_bytes: LINK_MAX_LINE,
};
/// What a TS6 peer may send. TS6 servers speak 512-byte RFC lines; this
/// leaves generous room for them while keeping every line we relay from
/// the bridge — re-encoded with a source mask, a minted msgid and a server
/// time — far inside [`LINK_MAX_LINE`], which native peers enforce.
const TS6_MAX_LINE: usize = 4096;
const TS6_LIMITS: Limits = Limits {
    max_tag_bytes: 4096,
    max_body_bytes: TS6_MAX_LINE,
};
const RECONNECT_DELAY: Duration = Duration::from_secs(30);
/// How long one address of a peer may take to accept the TCP connection.
const LINK_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// A link that was quiet for this long is asked for a sign of life.
pub const LINK_PING_AFTER: Duration = Duration::from_secs(60);
/// How long the peer has to answer before the link is given up.
pub const LINK_PING_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an inbound link connection may take to complete TLS.
const LINK_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Inbound link connections that may be in the TLS handshake at once.
pub const MAX_PENDING_LINK_HANDSHAKES: usize = 64;
pub(crate) const LINK_SENDQ: usize = 4096;

/// Attempt a single outbound link to `peer` (operator `CONNECT`). Unlike
/// [`run_outbound`], it makes exactly one attempt and returns its result rather
/// than looping — so a manual `CONNECT` does not spawn a competing reconnect
/// loop alongside any config-driven one.
///
/// # Errors
///
/// Returns an error if the peer has no connect address or the attempt fails.
pub async fn connect_now(
    peer: LinkConfig,
    server: Arc<Server>,
    client_config: Arc<rustls::ClientConfig>,
) -> Result<()> {
    let Some(target) = &peer.connect else {
        bail!("link {} has no connect address (accept-only)", peer.name);
    };
    connect_once(&peer, target, &server, &client_config).await
}

/// Keep an outbound link to `peer` up, reconnecting on failure. The loop ends
/// when the peer is removed from the config (`REHASH`) or taken down by an
/// operator `SQUIT`; each retry re-reads the current config, so a `REHASH`ed
/// address, fingerprint, or TLS certificate takes effect on the next attempt.
pub async fn run_outbound(mut peer: LinkConfig, server: Arc<Server>) {
    loop {
        let Some(target) = peer.connect.clone() else {
            return; // accept-only link
        };
        // Re-read the live client TLS config each attempt so a `REHASH`
        // certificate swap is presented on the next (re)connect rather than
        // pinning the material captured when this loop was first spawned.
        match server.link_client_config() {
            Some(client_config) => {
                match connect_once(&peer, &target, &server, &client_config).await {
                    Ok(()) => info!(peer = %peer.name, "S2S link closed"),
                    Err(err) => {
                        warn!(peer = %peer.name, err = %format!("{err:#}"), "S2S link error")
                    }
                }
            }
            None => warn!(peer = %peer.name, "no link TLS configuration; retrying"),
        }
        tokio::time::sleep(RECONNECT_DELAY).await;
        if server.link_admin_down(&peer.name) {
            info!(peer = %peer.name, "link closed by operator SQUIT; not reconnecting");
            return;
        }
        match server.link_config_by_name(&peer.name) {
            Some(current) => peer = current,
            None => {
                info!(peer = %peer.name, "link removed from config; not reconnecting");
                return;
            }
        }
    }
}

/// A TCP connection to `target`: its addresses are tried in turn, each for a
/// bounded time.
async fn dial(target: &HostPort) -> Result<TcpStream> {
    let addresses = tokio::time::timeout(LINK_CONNECT_TIMEOUT, target.resolve())
        .await
        .with_context(|| format!("resolving {target} timed out"))?
        .with_context(|| format!("resolving {target}"))?;
    let mut last = anyhow::anyhow!("{target} has no address");
    for addr in addresses {
        match tokio::time::timeout(LINK_CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
            Ok(Ok(tcp)) => return Ok(tcp),
            Ok(Err(err)) => last = anyhow::anyhow!("connecting to {addr}: {err}"),
            Err(_) => last = anyhow::anyhow!("connecting to {addr} timed out"),
        }
    }
    Err(last)
}

async fn connect_once(
    peer: &LinkConfig,
    target: &HostPort,
    server: &Arc<Server>,
    client_config: &Arc<rustls::ClientConfig>,
) -> Result<()> {
    let tcp = dial(target).await?;
    let connector = TlsConnector::from(client_config.clone());
    let domain = rustls::pki_types::ServerName::try_from("ferrixd-link")
        .map_err(|e| anyhow::anyhow!("invalid link server name: {e}"))?;
    let tls = tokio::time::timeout(LINK_HANDSHAKE_TIMEOUT, connector.connect(domain, tcp))
        .await
        .context("TLS handshake timed out")?
        .context("TLS handshake")?;

    let fingerprint = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(<[_]>::first)
        .map(crate::tls::fingerprint_of);
    info!(
        event = "link.tls",
        peer = %peer.name,
        kx = crate::tls::kx_group(tls.get_ref().1).as_deref().unwrap_or("?"),
        "outbound link TLS established"
    );
    let pin = fingerprint
        .as_deref()
        .and_then(|fp| peer.pin_match(fp, crate::state::now_millis()));
    match pin {
        Some(PinMatch::Current) => {}
        Some(PinMatch::Next) => info!(
            event = "link.pin_rotation",
            peer = %peer.name,
            "peer presented its successor certificate (next_fingerprint)"
        ),
        Some(PinMatch::Expired) => {
            bail!("peer presented its rotated-out certificate (rotation_ends has passed)")
        }
        None => bail!("peer certificate fingerprint does not match the pinned value"),
    }

    match peer.protocol {
        LinkProtocol::Ferrix => establish(tls, &peer.password, &peer.name, server).await,
        LinkProtocol::Ts6 => establish_ts6(tls, &peer.password, &peer.name, server).await,
    }
}

/// Accept inbound links, matching each by its client-certificate fingerprint.
/// The acceptor is rebuilt per connection from `tls`, so a `REHASH` certificate
/// swap applies to new links too. The peer is looked up in the server's
/// *current* link configuration on every connection, so a `REHASH` that adds,
/// removes, or re-keys a `[[links]]` block governs the next inbound attempt
/// without a restart.
pub async fn run_link_listener(
    listener: TcpListener,
    tls: Arc<crate::tls::SharedServerTls>,
    server: Arc<Server>,
) -> Result<()> {
    let addr = listener
        .local_addr()
        .context("reading link listener address")?;
    info!(%addr, "S2S link listener accepting");
    // Until a peer has shown a pinned certificate it is anyone on the
    // internet: bound how many may sit in the TLS handshake, and for how
    // long, so silent connections cannot pile up tasks and descriptors
    // (which the client listeners share).
    let pending = Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_LINK_HANDSHAKES));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                warn!(%addr, %err, "link accept failed");
                tokio::time::sleep(crate::listener::ACCEPT_ERROR_PAUSE).await;
                continue;
            }
        };
        let Ok(slot) = pending.clone().try_acquire_owned() else {
            debug!(%peer, "too many pending link handshakes; dropping connection");
            drop(stream);
            continue;
        };
        let acceptor = tls.acceptor();
        let server = server.clone();
        tokio::spawn(async move {
            let tls =
                match tokio::time::timeout(LINK_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
                    Ok(Ok(tls)) => tls,
                    Ok(Err(err)) => {
                        debug!(%peer, %err, "link TLS handshake failed");
                        return;
                    }
                    Err(_) => {
                        debug!(%peer, "link TLS handshake timed out");
                        return;
                    }
                };
            let fingerprint = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(<[_]>::first)
                .map(crate::tls::fingerprint_of);
            let Some(fingerprint) = fingerprint else {
                warn!(%peer, "inbound link presented no certificate");
                return;
            };
            let kx = crate::tls::kx_group(tls.get_ref().1);
            debug!(%peer, kx = kx.as_deref().unwrap_or("?"), "inbound link TLS established");
            let Some(link) = server.link_config_by_fingerprint(&fingerprint) else {
                if let Some(expired) = server.link_with_expired_pin(&fingerprint) {
                    warn!(%peer, link = %expired.name, "inbound link presented a rotated-out certificate (rotation_ends has passed)");
                } else {
                    warn!(%peer, "inbound link certificate is not a configured peer");
                }
                return;
            };
            // A configured peer: it no longer counts as pending.
            drop(slot);
            if link.next_fingerprint.as_deref() == Some(fingerprint.as_str()) {
                info!(event = "link.pin_rotation", peer = %link.name, "inbound peer presented its successor certificate (next_fingerprint)");
            }
            let result = match link.protocol {
                LinkProtocol::Ferrix => establish(tls, &link.password, &link.name, &server).await,
                LinkProtocol::Ts6 => establish_ts6(tls, &link.password, &link.name, &server).await,
            };
            if let Err(err) = result {
                warn!(peer = %link.name, err = %format!("{err:#}"), "inbound S2S link error");
            }
        });
    }
}

/// The longest a peer's burst may keep its `netjoin` batch open.
const NETJOIN_MAX: Duration = Duration::from_secs(30);

/// Exchange `PASS` and `SERVER` with the peer. Returns its SID, name and
/// description.
async fn handshake<R, W>(
    reader: &mut FramedRead<R, IrcCodec>,
    writer: &mut FramedWrite<W, IrcCodec>,
    token: &str,
    expected_peer: &str,
    server: &Arc<Server>,
) -> Result<(String, String, String)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    writer
        .send(
            LinkMessage::Pass {
                token: token.to_owned(),
            }
            .to_line(),
        )
        .await?;
    writer
        .send(
            LinkMessage::Server {
                name: server.info.name.clone(),
                sid: server.info.sid.clone(),
                description: server.info.description.clone(),
            }
            .to_line(),
        )
        .await?;

    let LinkMessage::Pass { token: peer_token } = next_message(reader).await? else {
        bail!("expected PASS from peer");
    };
    if !crate::s2s::tokens_match(&peer_token, token) {
        let _ = writer
            .send(
                LinkMessage::Error {
                    reason: "Bad link password".to_owned(),
                }
                .to_line(),
            )
            .await;
        bail!("link password mismatch");
    }
    let LinkMessage::Server {
        name,
        sid,
        description,
    } = next_message(reader).await?
    else {
        bail!("expected SERVER from peer");
    };
    if name != expected_peer {
        bail!("peer announced unexpected server name {name:?}");
    }
    Ok((sid, name, description))
}

/// Run the handshake, register the link, burst, then drive it until it drops.
async fn establish<S>(
    stream: S,
    token: &str,
    expected_peer: &str,
    server: &Arc<Server>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (rd, wr) = tokio::io::split(stream);
    let mut reader = FramedRead::new(rd, IrcCodec::new(LINK_MAX_LINE));
    let mut writer = FramedWrite::new(wr, IrcCodec::new(LINK_MAX_LINE));

    let _open = server.open_guard();
    let (sid, name, description) = tokio::time::timeout(
        LINK_HANDSHAKE_TIMEOUT,
        handshake(&mut reader, &mut writer, token, expected_peer, server),
    )
    .await
    .context("server handshake timed out")??;

    // Loop prevention: refuse the link if this server (or its name) is already
    // in the network via another path — the network must stay a tree.
    let (tx, rx) = mpsc::channel::<Bytes>(LINK_SENDQ);
    let handle = LinkHandle::new(sid.clone(), name.clone(), description, tx);
    if let Err(reason) = server.try_register_link(handle.clone()) {
        let _ = writer
            .send(
                LinkMessage::Error {
                    reason: reason.clone(),
                }
                .to_line(),
            )
            .await;
        bail!("link refused: {reason}");
    }
    info!(event = "link.up", peer = %name, %sid, protocol = "ferrix", "S2S link established");
    server.snotice(crate::oper::Watch::Link, &format!("{name} ({sid}) linked"));
    // The peer's burst JOINs reach local clients in one `netjoin` batch,
    // closed at its end-of-burst PING (or after NETJOIN_MAX at the latest).
    {
        let reference = server.begin_netjoin(&sid);
        let (server, sid) = (server.clone(), sid.clone());
        tokio::spawn(async move {
            tokio::time::sleep(NETJOIN_MAX).await;
            server.end_netjoin_ref(&sid, &reference);
        });
    }

    // Full-duplex: a writer task drains the mailbox; announce + burst; read loop.
    let shutdown = handle.shutdown_signal();
    server.announce_link_to_others(&handle);
    // The burst goes out first, whole: it never competes for the queue.
    let burst = server.burst_lines(&sid);
    let writing = tokio::spawn(link_writer(writer, burst, rx));

    let result = read_loop(&mut reader, &sid, server, &shutdown).await;
    // Its unfinished multiline messages first, with room for each (TS6
    // peers never open one).
    server.end_link(&handle).await;
    drop(handle);
    finish_writer(writing, WRITER_GRACE).await;
    info!(event = "link.down", peer = %name, protocol = "ferrix", "S2S link down");
    server.snotice(crate::oper::Watch::Link, &link_down_text(&name, &result));
    result
}

/// The server notice for the end of a link.
fn link_down_text(name: &str, result: &Result<()>) -> String {
    match result {
        Ok(()) => format!("link to {name} closed"),
        Err(err) => format!("link to {name} lost: {err:#}"),
    }
}

/// Notices a peer that no longer answers: a dead route closes no connection,
/// and its users would stay for as long as nothing overflows.
struct Keepalive {
    tick: tokio::time::Interval,
    quiet_since: tokio::time::Instant,
    asked: Option<tokio::time::Instant>,
}

impl Keepalive {
    fn new() -> Self {
        let mut tick = tokio::time::interval(LINK_PING_AFTER / 6);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            tick,
            quiet_since: tokio::time::Instant::now(),
            asked: None,
        }
    }

    /// The peer sent something, or could not be read for a while.
    fn heard(&mut self) {
        self.quiet_since = tokio::time::Instant::now();
        self.asked = None;
    }

    /// Ask the peer if it is time to.
    ///
    /// # Errors
    ///
    /// If it was asked and has not answered.
    fn check(&mut self, server: &Server, peer_sid: &str) -> Result<()> {
        match self.asked {
            Some(at) if at.elapsed() >= LINK_PING_TIMEOUT => bail!(
                "ping timeout: no answer for {} seconds",
                self.quiet_since.elapsed().as_secs()
            ),
            None if self.quiet_since.elapsed() >= LINK_PING_AFTER => {
                self.asked = Some(tokio::time::Instant::now());
                let token = server.info.name.clone();
                server.send_to_link(
                    peer_sid,
                    LinkMessage::Ping {
                        token,
                        topic_ts: false,
                    }
                    .to_line(),
                );
                Ok(())
            }
            _ => Ok(()),
        }
    }

    /// Wait until this peer's lines cannot outrun the other links' queues.
    async fn room(&mut self, server: &Server, peer_sid: &str) {
        let before = tokio::time::Instant::now();
        server.room_on_other_links(peer_sid).await;
        // Nothing was read meanwhile, so nothing was missing either.
        if before.elapsed() >= Duration::from_secs(1) {
            self.heard();
        }
    }
}

/// How soon the next expired multiline message of a peer is delivered after
/// one was: soon, but with the peer's frames read in between.
const BATCH_EXPIRY_NEXT: std::time::Duration = std::time::Duration::from_millis(10);

/// Apply inbound link messages to network state until the link closes or a local
/// `SQUIT` fires `shutdown`.
async fn read_loop<R>(
    reader: &mut FramedRead<R, IrcCodec>,
    peer_sid: &str,
    server: &Arc<Server>,
    shutdown: &tokio::sync::Notify,
) -> Result<()>
where
    R: AsyncRead + Unpin,
{
    // A multiline message from this peer whose end never came is delivered
    // with what it has once its time is up (see `RemoteBatch`).
    let mut batch_expiry = tokio::time::interval(std::time::Duration::from_secs(5));
    batch_expiry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut keepalive = Keepalive::new();
    loop {
        // Never let this peer's lines outrun the other links' queues.
        keepalive.room(server, peer_sid).await;
        let frame = tokio::select! {
            biased;
            () = shutdown.notified() => {
                info!(%peer_sid, "link closed by local SQUIT");
                return Ok(());
            }
            _ = batch_expiry.tick() => {
                // One batch per tick, waiting for room on the links it goes
                // out on alone (no frame of this peer is read meanwhile, so
                // it fans out into what was waited for). More expired ones
                // come on the next ticks, soon, with this peer's frames read
                // in between; a local SQUIT ends the wait.
                if let Some((msgid, frames)) = server.next_expired_remote_batch(peer_sid) {
                    let room = tokio::select! {
                        biased;
                        () = shutdown.notified() => {
                            info!(%peer_sid, "link closed by local SQUIT");
                            return Ok(());
                        }
                        room = server.room_for_remote_batch(peer_sid, &msgid, frames) => room,
                    };
                    server.flush_expired_remote_batch(peer_sid, &msgid);
                    drop(room);
                    if server.next_expired_remote_batch(peer_sid).is_some() {
                        batch_expiry.reset_after(BATCH_EXPIRY_NEXT);
                    }
                }
                continue;
            }
            frame = reader.next() => frame,
            // Last: only when the peer has sent nothing that waits here.
            _ = keepalive.tick.tick() => {
                keepalive.check(server, peer_sid)?;
                continue;
            }
        };
        let Some(frame) = frame else {
            return Ok(());
        };
        keepalive.heard();
        let frame = frame?;
        let Ok(parsed) = Message::parse_with(&frame, &LINK_LIMITS) else {
            continue;
        };
        let Some(link_msg) = LinkMessage::from_message(&parsed) else {
            debug!("unhandled link message");
            continue;
        };
        // `&` channels are server-local (RFC 2811): a peer has no business
        // telling us about one, and honouring it would merge two unrelated
        // local channels across the link.
        if link_msg.names_local_channel() {
            warn!(%peer_sid, "dropping S2S frame about a server-local & channel");
            continue;
        }
        // The end of a multiline message fans out into all its lines at
        // once: room for every one of them first. A local SQUIT ends the
        // wait, as it does the expiry's. The room is kept until the lines
        // are queued (see `LinkRoom`).
        let room = if let LinkMessage::MultilineEnd { msgid, .. } = &link_msg {
            let frames = server.remote_batch_frames(msgid);
            Some(tokio::select! {
                biased;
                () = shutdown.notified() => {
                    info!(%peer_sid, "link closed by local SQUIT");
                    return Ok(());
                }
                room = server.room_for_remote_batch(peer_sid, msgid, frames) => room,
            })
        } else {
            None
        };
        // Serialized copy for multi-hop forwarding: state changes applied from
        // this link are re-announced down every OTHER link (loop-free on a
        // link tree), so servers more than one hop away stay in sync.
        let link_msg = from_known_source(server, peer_sid, link_msg);
        let raw = link_msg.to_line();
        let changes = crate::crossing::changes_of(&link_msg);
        if let LinkMessage::Stopic {
            channel, source, ..
        }
        | LinkMessage::Smode {
            channel, source, ..
        } = &link_msg
            && server.channel_ts(channel) == 0
            && link_source_authorized(server, peer_sid, source)
            && !server.burst_channel_is_gone(peer_sid, channel)
        {
            server.relay_ordered(|| server.note_late_change(link_msg.clone()));
        }
        match link_msg {
            LinkMessage::Uid {
                sid,
                uid,
                nick,
                user,
                host,
                account,
                realname,
                ..
            } => {
                // Origin enforcement: the uid must belong to the claimed SID, and
                // this peer must be authorised to route that SID (first announcer
                // wins; our own SID is never accepted). Otherwise a peer could
                // inject users attributed to another server — or to us.
                if !uid.starts_with(&sid) || !server.route_authorize(peer_sid, &sid) {
                    warn!(%peer_sid, %sid, %uid, "rejecting UID with unauthorised origin");
                    continue;
                }
                let early = server.take_early_umodes(peer_sid, &uid);
                match server.accept_remote_user(RemoteUser {
                    server_sid: sid,
                    uid: uid.clone(),
                    nick,
                    user,
                    host,
                    account: (account != "*").then_some(account),
                    realname,
                    away: None,
                    oper: false,
                    invisible: false,
                    bot: false,
                    only_accounts: false,
                    of_server: false,
                    epoch: String::new(),
                }) {
                    Some(kill) => {
                        // The incoming user lost a collision: reject it at its
                        // origin instead of forwarding the introduction.
                        server.send_to_link(peer_sid, kill.to_line());
                    }
                    None => {
                        server.forward_to_links(peer_sid, &raw);
                        if let Some(flags) = early {
                            server.remote_umode(&uid, &flags);
                            let msg = LinkMessage::Sumode { uid, flags };
                            server.forward_to_links(peer_sid, &msg.to_line());
                        }
                    }
                }
            }
            LinkMessage::Service {
                sid,
                name,
                kind,
                info,
            } => {
                // A peer may announce services only on servers it routes.
                if !server.route_authorize(peer_sid, &sid) {
                    warn!(%peer_sid, %sid, %name, "rejecting SVC with unauthorised origin");
                } else if server.accept_remote_service(&sid, &name, &kind, &info) {
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %name, "rejecting SVC for a name already in use");
                }
            }
            LinkMessage::AccountSync {
                account,
                updated_ms,
                fields,
            } => {
                // Account records are network state, trusted like SBAN (all
                // links are mutually authenticated); last writer wins, so a
                // stale or looping copy changes nothing and stops here.
                if server.apply_remote_account(&account, updated_ms, &fields) {
                    server.forward_to_links(peer_sid, &raw);
                }
            }
            LinkMessage::KeySync {
                account,
                device,
                updated_ms,
                record,
            } => {
                if server.apply_remote_device(&account, &device, updated_ms, &record) {
                    server.forward_to_links(peer_sid, &raw);
                }
            }
            LinkMessage::KeyMail {
                id,
                time_ms,
                sender,
                recipients,
            } => {
                server.begin_remote_key_mail(peer_sid, &id, time_ms, &sender, &recipients);
            }
            LinkMessage::KeyMailData { id, last, piece } => {
                server.remote_key_mail_piece(peer_sid, &id, last, &piece);
            }
            LinkMessage::KeyMailAck { device, ids } => {
                if server.apply_remote_key_ack(&device, &ids) {
                    server.forward_to_links(peer_sid, &raw);
                }
            }
            LinkMessage::KeptMessage {
                msgid,
                time_ms,
                source,
                account,
                target,
                notice,
                bot,
                sealed,
            } => {
                let kind = if notice {
                    crate::history::MessageKind::Notice
                } else {
                    crate::history::MessageKind::PrivMsg
                };
                let message = crate::history::StoredMessage {
                    withheld_from: None,
                    tags: None,
                    bot,
                    msgid,
                    time_ms: time_ms.min(crate::state::now_millis()),
                    source,
                    account: Some(account),
                    kind,
                    target,
                    text: crate::e2ee::stored_text("", Some(&sealed)),
                };
                server.keep_remote_sealed(peer_sid, message, &sealed, &raw);
            }
            LinkMessage::CallSync { id, channel, state } => {
                crate::calls::on_link_sync(server, peer_sid, &id, &channel, &state, &raw);
            }
            LinkMessage::CallEnd { id, reason } => {
                crate::calls::on_link_end(server, peer_sid, &id, &reason, &raw);
            }
            LinkMessage::CallParticipant {
                id,
                uid,
                joined,
                data,
            } => {
                crate::calls::on_link_participant(server, peer_sid, &id, &uid, joined, &data, &raw);
            }
            LinkMessage::CallModerate {
                id,
                source,
                action,
                target,
                key,
                at,
                reason,
            } => {
                crate::calls::on_link_moderate(
                    server, peer_sid, &id, &source, &action, &target, &key, at, &reason, &raw,
                );
            }
            LinkMessage::CallInvite { source, target, id } => {
                crate::calls::on_link_invite(server, peer_sid, &source, &target, &id, &raw);
            }
            LinkMessage::AccountDrop {
                account,
                updated_ms,
                of,
            } => {
                // A valid drop goes on even if this server could not store
                // it: the rest of the network must not depend on its disk.
                if server.drop_remote_account(&account, updated_ms, of)
                    != crate::state::AccountDrop::Refused
                {
                    server.forward_to_links(peer_sid, &raw);
                }
            }
            LinkMessage::NickHold {
                nick,
                secs,
                account,
            } => {
                // A nick-level hint, trusted network-wide like SBAN: every
                // link is mutually authenticated. Capped by our own policy.
                let account = (account != "*").then_some(account.as_str());
                server.apply_remote_nick_hold(&nick, secs, account);
                server.forward_to_links(peer_sid, &raw);
            }
            LinkMessage::ServiceQuit { name } => {
                let folded = server.fold(&name);
                let owned = server.services.find(&folded).is_some_and(|svc| {
                    svc.local_id.is_none() && server.route_authorize(peer_sid, &svc.sid)
                });
                if owned {
                    server.services.remove(&folded);
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %name, "rejecting SVCQUIT with unauthorised origin");
                }
            }
            LinkMessage::Kill { uid, reason } => {
                // A peer may KILL a user it routes; a uid in our own namespace is
                // the legitimate cross-server (network) KILL path.
                if server.owns_local_uid(&uid) {
                    server.restating_channels_of(&uid, peer_sid, || {
                        server.kill_by_uid(&uid, &reason);
                    });
                } else if server.remote_uid_authorized(peer_sid, &uid) {
                    server.kill_by_uid(&uid, &reason);
                    server.forward_to_links(peer_sid, &raw);
                } else if let Some(victim) = server.remote_user_by_uid(&uid) {
                    // An oper KILL travelling *towards* the victim's server
                    // (issued elsewhere in the tree): pass it along the route.
                    // The owner disconnects the client and the resulting QUIT
                    // purges everyone's bookkeeping on the way back.
                    server.restating_channels_of(&uid, peer_sid, || {
                        server.send_towards(&victim.server_sid, raw.clone());
                    });
                } else {
                    warn!(%peer_sid, %uid, "rejecting KILL with unauthorised origin");
                }
            }
            LinkMessage::Nick { uid, nick } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    if server.remote_nick_change(&uid, &nick) {
                        server.forward_to_links(peer_sid, &raw);
                    }
                } else {
                    warn!(%peer_sid, %uid, "rejecting NICK with unauthorised origin");
                }
            }
            LinkMessage::Quit { uid, reason } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_quit(&uid, &reason);
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %uid, "rejecting QUIT with unauthorised origin");
                }
            }
            LinkMessage::UserMessage {
                source,
                target,
                notice,
                msgid,
                time_ms,
                tags,
                text,
            } => {
                if server.remote_source_authorized(peer_sid, &source) {
                    // A line of a multiline message is kept for the whole.
                    if server.remote_batch_line(
                        peer_sid,
                        &source,
                        &target,
                        notice,
                        msgid.as_deref(),
                        &text,
                    ) {
                        continue;
                    }
                    // Delivers locally, or forwards towards the target's server.
                    server.deliver_remote_message(
                        &source, &target, notice, msgid, time_ms, tags, &text,
                    );
                } else {
                    warn!(%peer_sid, %source, "rejecting relayed DM with forged source");
                }
            }
            LinkMessage::MultilineStart {
                msgid,
                source,
                target,
                notice,
                time_ms,
                tags,
            } => {
                if server.remote_source_authorized(peer_sid, &source) {
                    server
                        .remote_batch_open(peer_sid, msgid, source, target, notice, time_ms, tags);
                } else {
                    warn!(%peer_sid, %source, "rejecting SMULTI with forged source");
                }
            }
            LinkMessage::MultilineEnd {
                msgid,
                source,
                target,
            } => {
                // Delivers, records and passes on the whole message.
                server.remote_batch_close(peer_sid, &msgid, &source, &target);
                drop(room);
            }
            LinkMessage::TagMessage {
                source,
                target,
                tags,
                origin,
            } => {
                if server.remote_source_authorized(peer_sid, &source) {
                    // Delivers locally and relays onward (channel) or routes to
                    // the target's server (user).
                    server.deliver_tagmsg(peer_sid, &source, &target, &tags, origin);
                } else {
                    warn!(%peer_sid, %source, "rejecting relayed TAGMSG with forged source");
                }
            }
            LinkMessage::Sjoin {
                channel,
                uid,
                op,
                voice,
                ts,
            } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    let created = server.relay_ordered(|| {
                        let before = server.channel_ts(&channel);
                        let created =
                            server.remote_join(&channel, &uid, MemberPrefix { op, voice }, ts);
                        if before != 0 && before < ts {
                            // They are in the older channel now, without status.
                            let join = LinkMessage::Sjoin {
                                channel: channel.clone(),
                                uid: uid.clone(),
                                op: false,
                                voice: false,
                                ts: before,
                            };
                            server.forward_to_links(peer_sid, &join.to_line());
                        } else {
                            server.forward_to_links(peer_sid, &raw);
                        }
                        server.settle_older_channel(peer_sid, &channel, before, ts);
                        if let Some(channel) = &created {
                            server.propagate_created_channel(channel, Some(peer_sid));
                        }
                        created
                    });
                    if let Some(channel) = created {
                        server.hold_to_access_list(&channel, &uid);
                    }
                } else {
                    warn!(%peer_sid, %uid, "rejecting SJOIN with unauthorised origin");
                }
            }
            LinkMessage::Spart {
                channel,
                uid,
                reason,
            } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.relay_ordered(|| {
                        server.remote_part(&channel, &uid, &reason);
                        server.forward_to_links(peer_sid, &raw);
                    });
                } else {
                    warn!(%peer_sid, %uid, "rejecting SPART with unauthorised origin");
                }
            }
            LinkMessage::ChanMessage {
                source,
                channel,
                notice,
                msgid,
                time_ms,
                tags,
                text,
            } => {
                if server.remote_source_authorized(peer_sid, &source) {
                    // A line of a multiline message is kept for the whole.
                    if server.remote_batch_line(
                        peer_sid,
                        &source,
                        &channel,
                        notice,
                        msgid.as_deref(),
                        &text,
                    ) {
                        continue;
                    }
                    // Delivers locally and relays to other peers with members.
                    server.deliver_channel_message(
                        peer_sid, &source, &channel, notice, msgid, time_ms, tags, &text,
                    );
                } else {
                    warn!(%peer_sid, %source, "rejecting relayed channel message with forged source");
                }
            }
            LinkMessage::Stopic {
                ts,
                channel,
                source,
                set_by,
                set_at,
                text,
            } => {
                let said = ts;
                let ts = server.topic_ts(peer_sid, ts);
                // What we take is the topic of our channel, whose age may be
                // another than that of the peer's.
                let relayed = |source: &str| {
                    LinkMessage::Stopic {
                        // (or it is gone here, and may live on behind us)
                        ts: match server.channel_ts(&channel) {
                            0 => ts,
                            ours => ours,
                        },
                        channel: channel.clone(),
                        source: source.to_owned(),
                        set_by: set_by.clone(),
                        set_at,
                        text: text.clone(),
                    }
                    .to_line()
                };
                if source == "*" {
                    if server.burst_channel_is_gone(peer_sid, &channel) {
                        continue;
                    }
                    server.relay_ordered(|| {
                        server.give_way_to_older_channel(peer_sid, &channel, ts);
                        if server.is_of_younger_channel(&channel, ts) {
                            server.tell_of_older_topic(peer_sid, &channel, said);
                            return;
                        }
                        let outcome =
                            server.remote_burst_topic(peer_sid, &channel, &set_by, set_at, &text);
                        relay_burst(server, peer_sid, outcome, &relayed(&source));
                        server.settle_crossed(peer_sid, &channel, changes, true);
                        server.tell_of_older_topic(peer_sid, &channel, said);
                    });
                } else if link_source_authorized(server, peer_sid, &source) {
                    server.relay_ordered(|| {
                        server.give_way_to_older_channel(peer_sid, &channel, ts);
                        if server.is_of_younger_channel(&channel, ts) {
                            server.tell_of_older_topic(peer_sid, &channel, said);
                            return;
                        }
                        server.remote_topic(&channel, &source, &set_by, set_at, &text);
                        server.forward_to_links(peer_sid, &relayed(&source));
                        server.settle_crossed(peer_sid, &channel, changes, false);
                        server.tell_of_older_topic(peer_sid, &channel, said);
                    });
                } else {
                    warn!(%peer_sid, %source, "rejecting STOPIC with unauthorised origin");
                }
            }
            LinkMessage::Smode {
                channel,
                source,
                ts,
                flags,
                args,
            } => {
                if source == "*" {
                    if server.burst_channel_is_gone(peer_sid, &channel) {
                        continue;
                    }
                    server.relay_ordered(|| {
                        server.give_way_to_older_channel(peer_sid, &channel, ts);
                        let set = crate::crossing::without_defaults(&flags, &args);
                        let (flags, args) = match &set {
                            Some((flags, args)) => (flags.as_str(), *args),
                            None => (flags.as_str(), args.as_slice()),
                        };
                        let outcome = server.remote_burst_mode(peer_sid, &channel, ts, flags, args);
                        relay_burst(server, peer_sid, outcome, &raw);
                        server.settle_crossed(peer_sid, &channel, changes, true);
                    });
                } else if link_source_authorized(server, peer_sid, &source) {
                    server.relay_ordered(|| {
                        server.give_way_to_older_channel(peer_sid, &channel, ts);
                        match server.without_ended(&channel, &flags, &args) {
                            None => {
                                server.remote_mode(&channel, &source, ts, &flags, &args);
                                server.forward_to_links(peer_sid, &raw);
                            }
                            Some((flags, _)) if flags.is_empty() => {}
                            Some((flags, args)) => {
                                server.remote_mode(&channel, &source, ts, &flags, &args);
                                let rest = LinkMessage::Smode {
                                    channel: channel.clone(),
                                    source,
                                    ts,
                                    flags,
                                    args,
                                };
                                server.forward_to_links(peer_sid, &rest.to_line());
                            }
                        }
                        server.settle_crossed(peer_sid, &channel, changes, false);
                    });
                } else {
                    warn!(%peer_sid, %source, "rejecting SMODE with unauthorised origin");
                }
            }
            LinkMessage::Skick {
                channel,
                source,
                target,
                reason,
            } => {
                if link_source_authorized(server, peer_sid, &source) {
                    relay_skick(server, peer_sid, &channel, &source, &target, &reason, &raw);
                } else {
                    warn!(%peer_sid, %source, "rejecting SKICK with unauthorised origin");
                }
            }
            LinkMessage::Saway { uid, reason } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_away(&uid, reason.as_deref());
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %uid, "rejecting SAWAY with unauthorised origin");
                }
            }
            LinkMessage::Saccount { uid, account } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_account(&uid, (account != "*").then_some(account.as_str()));
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %uid, "rejecting SACCOUNT with unauthorised origin");
                }
            }
            LinkMessage::Ssu { sid, uid, account } => {
                if server.is_behind_link(peer_sid, &sid) {
                    let account = (account != "*").then_some(account.as_str());
                    server.services_login(peer_sid, &sid, &uid, account);
                } else {
                    warn!(%peer_sid, %sid, "rejecting SSU with unauthorised origin");
                }
            }
            LinkMessage::Ssetname { uid, realname } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_setname(&uid, &realname);
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %uid, "rejecting SSETNAME with unauthorised origin");
                }
            }
            LinkMessage::Schghost { uid, host, user } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_chghost(&uid, &host, user.as_deref());
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %uid, "rejecting SCHGHOST with unauthorised origin");
                }
            }
            LinkMessage::Swallops { source, text } => {
                // Operator broadcasts are trusted network-wide (like KILL); the
                // source is a display prefix, not a forgeable local user.
                server.remote_wallops(&source, &text);
                server.forward_to_links(peer_sid, &raw);
            }
            LinkMessage::Sinvite {
                source,
                target,
                channel,
            } => {
                if source == "*" {
                    // Burst form: an invitation that was already pending on the
                    // peer. `target` is a folded nick, and nobody is notified —
                    // this only restores the `+i` bypass.
                    if server.burst_channel_is_gone(peer_sid, &channel) {
                        continue;
                    }
                    server.remote_invite_pending(&target, &channel);
                    server.forward_to_links(peer_sid, &raw);
                } else if !server.remote_uid_authorized(peer_sid, &source) {
                    warn!(%peer_sid, %source, "rejecting SINVITE with unauthorised origin");
                } else if server.owns_local_uid(&target) {
                    server.remote_invite(&source, &target, &channel);
                } else if let Some(user) = server.remote_user_by_uid(&target) {
                    // Not ours: pass it along the route towards the target.
                    server.send_towards(&user.server_sid, raw.clone());
                }
            }
            LinkMessage::Sumode { uid, flags } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_umode(&uid, &flags);
                    server.forward_to_links(peer_sid, &raw);
                } else if !server.keep_early_umodes(peer_sid, &uid, &flags) {
                    warn!(%peer_sid, %uid, "rejecting SUMODE with unauthorised origin");
                }
            }
            LinkMessage::Sknock {
                source,
                channel,
                mask,
            } => {
                if server.remote_uid_authorized(peer_sid, &source) {
                    server.remote_knock(&channel, &mask);
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %source, "rejecting SKNOCK with unauthorised origin");
                }
            }
            LinkMessage::Sredact {
                source,
                target,
                msgid,
                reason,
                sealed_for,
            } => {
                if link_source_authorized(server, peer_sid, &source) {
                    server.remote_redact(&source, &target, &msgid, &reason, sealed_for.as_deref());
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %source, "rejecting SREDACT with unauthorised origin");
                }
            }
            LinkMessage::Srename {
                source,
                old,
                new,
                reason,
            } => {
                if link_source_authorized(server, peer_sid, &source) {
                    server.remote_rename(&source, &old, &new, &reason, || {
                        server.forward_to_links(peer_sid, &raw);
                    });
                } else {
                    warn!(%peer_sid, %source, "rejecting SRENAME with unauthorised origin");
                }
            }
            LinkMessage::Sban {
                add,
                mask,
                set_by,
                reason,
            } => {
                // Network bans are trusted network-wide and flooded to every
                // server (same trust model as KILL/WALLOPS).
                server.remote_gline(add, &mask, &set_by, &reason);
                server.forward_to_links(peer_sid, &raw);
            }
            LinkMessage::SbanEnd {
                mask,
                set_by,
                expires_at,
            } => {
                server.remote_gline_end(&mask, &set_by, expires_at);
                server.forward_to_links(peer_sid, &raw);
            }
            LinkMessage::Sserver {
                name,
                sid,
                uplink,
                description,
            } => {
                // A topology introduction. If the announced server is already
                // known through another path, this link closes a cycle: refuse
                // it and drop the link (the network must stay a tree).
                match server.accept_remote_server(
                    peer_sid,
                    crate::state::RemoteServer {
                        sid,
                        name,
                        uplink,
                        description,
                    },
                ) {
                    Ok(()) => {
                        server.forward_to_links(peer_sid, &raw);
                        server.tell_of_plugin_bots(peer_sid);
                    }
                    Err(reason) => {
                        warn!(%peer_sid, %reason, "dropping link: topology cycle detected");
                        server.send_to_link(peer_sid, LinkMessage::Error { reason }.to_line());
                        break;
                    }
                }
            }
            LinkMessage::Ping { token, topic_ts } => {
                // The peer's burst ends with a PING carrying its own SID.
                if token == peer_sid {
                    server.end_burst(peer_sid, topic_ts);
                }
                server.send_to_link(peer_sid, LinkMessage::Pong { token }.to_line());
            }
            LinkMessage::Pong { token } => server.link_answered(peer_sid, &token),
            LinkMessage::Squit { sid, reason } => {
                if sid == peer_sid {
                    // The peer itself is going down: the whole link drops (and
                    // `drop_link` splits everything behind it).
                    info!(%sid, %reason, "peer SQUIT");
                    break;
                }
                // A server further away split: drop just that subtree, and let
                // the rest of the network do the same.
                if server.route_owner(&sid).as_deref() == Some(peer_sid) {
                    info!(%sid, %reason, "downstream SQUIT");
                    server.split_remote_server(&sid, "*.net *.split");
                    server.forward_to_links(peer_sid, &raw);
                } else {
                    warn!(%peer_sid, %sid, "rejecting SQUIT with unauthorised origin");
                }
            }
            LinkMessage::Error { reason } => {
                warn!(%reason, "peer link error");
                break;
            }
            other => debug!(?other, "unhandled link message"),
        }
    }
    Ok(())
}

/// Pass a topic or mode line of a peer's burst (`raw`) on to the other links:
/// or, where it conflicted with ours, what both settled on, which the peer
/// gets too (one older than 1.12 has just taken our side of the conflict).
fn relay_burst(server: &Server, peer_sid: &str, outcome: BurstOutcome, raw: &Bytes) {
    match outcome {
        BurstOutcome::Taken => server.forward_to_links(peer_sid, raw),
        BurstOutcome::Same => {}
        BurstOutcome::Settled(settled) => {
            let line = settled.to_line();
            server.send_to_link(peer_sid, line.clone());
            server.forward_to_links(peer_sid, &line);
        }
    }
}

/// Whether `source` is a legitimate origin for state arriving on the link from
/// `peer_sid`: an acting user's uid, `*` for the peer server itself (a burst),
/// or the name of a server reachable through that peer — which is how a
/// plugin-driven change is attributed to the node whose plugin made it, rather
/// than restating anonymous state the way a burst does.
fn link_source_authorized(server: &Server, peer_sid: &str, source: &str) -> bool {
    source == "*"
        || server.remote_uid_authorized(peer_sid, source)
        || server.server_source_authorized(peer_sid, source)
}

/// What a user did right before a nick collision took it off this server is
/// done where it was: only its introduction and its memberships are void. The
/// change is taken as its server's, which the next servers know, too.
fn from_known_source(server: &Server, peer_sid: &str, mut msg: LinkMessage) -> LinkMessage {
    if let LinkMessage::Stopic { source, .. }
    | LinkMessage::Smode { source, .. }
    | LinkMessage::Skick { source, .. }
    | LinkMessage::Sredact { source, .. }
    | LinkMessage::Srename { source, .. } = &mut msg
        && let Some(name) = server.server_of_unknown_uid(peer_sid, source)
    {
        *source = name;
    }
    msg
}

/// Drain the mailbox to the link socket.
async fn link_writer<W>(
    mut writer: FramedWrite<W, IrcCodec>,
    burst: Vec<Bytes>,
    mut rx: mpsc::Receiver<Bytes>,
) where
    W: AsyncWrite + Unpin,
{
    let mut burst = burst.into_iter();
    while let Some(bytes) = next_line(&mut burst, &mut rx).await {
        if writer.send(bytes).await.is_err() {
            break;
        }
    }
    let _ = writer.close().await;
}

/// How long a link's writer may go on flushing (a parting `SQUIT`, say)
/// once its read loop has ended.
const WRITER_GRACE: Duration = Duration::from_secs(5);

/// Let a link's writer flush what is queued, but no longer than `grace`: a
/// peer that stops reading would otherwise keep the connection (whose read
/// half is already gone) open with the writer stuck, after the link was
/// dropped for an overflowing queue or a local `SQUIT`. Aborting the writer
/// drops its half and closes the connection.
async fn finish_writer(writing: tokio::task::JoinHandle<()>, grace: Duration) {
    let abort = writing.abort_handle();
    if tokio::time::timeout(grace, writing).await.is_err() {
        abort.abort();
        warn!(
            event = "link.writer_stalled",
            "link writer did not finish; connection closed"
        );
    }
}

/// The next line for a link's writer: the burst's, then the queue's.
async fn next_line(
    burst: &mut std::vec::IntoIter<Bytes>,
    rx: &mut mpsc::Receiver<Bytes>,
) -> Option<Bytes> {
    match burst.next() {
        Some(line) => Some(line),
        None => rx.recv().await,
    }
}

/// The [`LinkMessage`] of `line`, one of ours (with its CRLF).
pub(crate) fn parse_line(line: &[u8]) -> Option<LinkMessage> {
    let line = line.strip_suffix(b"\r\n").unwrap_or(line);
    LinkMessage::from_message(&Message::parse_with(line, &LINK_LIMITS).ok()?)
}

/// Read and decode the next [`LinkMessage`] (used during the handshake).
async fn next_message<R>(reader: &mut FramedRead<R, IrcCodec>) -> Result<LinkMessage>
where
    R: AsyncRead + Unpin,
{
    let frame = reader
        .next()
        .await
        .context("link closed during handshake")??;
    let parsed = Message::parse_with(&frame, &LINK_LIMITS)
        .map_err(|e| anyhow::anyhow!("malformed link line: {e}"))?;
    LinkMessage::from_message(&parsed).context("unrecognised link message")
}

// ---------------------------------------------------------------------------
// TS6 bridge transport (see `crate::ts6` for the grammar and translation).
// ---------------------------------------------------------------------------

/// Shared per-link TS6 state: the UID alias table (used by both directions)
/// and the peer's negotiated CAPAB set (used by the writer).
#[derive(Clone)]
struct Ts6Ctx {
    mapper: Arc<Mutex<UidMapper>>,
    caps: Arc<HashSet<String>>,
    /// The services of the link when it came up: they give the accounts of
    /// the other side their names here.
    services: Arc<Vec<String>>,
}

/// Cap on handshake lines before we give up (a TS6 peer sends 4–5).
const TS6_HANDSHAKE_MAX_LINES: usize = 32;

/// Exchange `PASS`, `CAPAB` and `SERVER` with a TS6 peer. Returns its SID,
/// name, description and capabilities.
async fn ts6_handshake<R, W>(
    reader: &mut FramedRead<R, IrcCodec>,
    writer: &mut FramedWrite<W, IrcCodec>,
    token: &str,
    expected_peer: &str,
    server: &Arc<Server>,
) -> Result<(String, String, String, HashSet<String>)>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    // Both ends send eagerly: PASS, CAPAB, SERVER, then SVINFO after the
    // peer's identity checks out.
    writer
        .send(
            Line::bare()
                .command("PASS")
                .param(token)
                .param("TS")
                .param("6")
                .trailing(&server.info.sid)
                .build(),
        )
        .await?;
    writer
        .send(
            Line::bare()
                .command("CAPAB")
                .trailing(ts6::OUR_CAPAB)
                .build(),
        )
        .await?;
    writer
        .send(
            Line::bare()
                .command("SERVER")
                .param(&server.info.name)
                .param("1")
                .trailing(&server.info.description)
                .build(),
        )
        .await?;

    let mut peer_caps: HashSet<String> = HashSet::new();
    let mut peer_sid: Option<String> = None;
    let mut peer_name: Option<String> = None;
    let mut peer_desc = String::new();
    let mut lines = 0_usize;
    while peer_sid.is_none() || peer_name.is_none() {
        lines += 1;
        if lines > TS6_HANDSHAKE_MAX_LINES {
            bail!("peer never completed the TS6 handshake");
        }
        let frame = reader
            .next()
            .await
            .context("link closed during TS6 handshake")??;
        let Ok(parsed) = Message::parse_with(&frame, &TS6_LIMITS) else {
            continue;
        };
        match ts6::parse_ts6(&parsed) {
            Ts6In::Pass { password, sid } => {
                if !crate::s2s::tokens_match(&password, token) {
                    let _ = writer
                        .send(
                            Line::bare()
                                .command("ERROR")
                                .trailing("Bad link password")
                                .build(),
                        )
                        .await;
                    bail!("TS6 link password mismatch");
                }
                if !ts6::valid_sid(&sid) {
                    bail!("peer announced malformed SID {sid:?}");
                }
                peer_sid = Some(sid);
            }
            Ts6In::Capab { caps } => peer_caps.extend(caps),
            Ts6In::Server { name, description } => {
                if name != expected_peer {
                    bail!("peer announced unexpected server name {name:?}");
                }
                peer_desc = description;
                peer_name = Some(name);
            }
            Ts6In::Svinfo { max, .. } => {
                if max < 6 {
                    bail!("peer only speaks TS{max}, need TS6");
                }
            }
            Ts6In::Error { reason } => bail!("peer error during TS6 handshake: {reason}"),
            _ => {}
        }
    }
    let (Some(sid), Some(name)) = (peer_sid, peer_name) else {
        bail!("TS6 handshake incomplete");
    };
    Ok((sid, name, peer_desc, peer_caps))
}

/// Run the TS6 handshake, register the link, burst, then drive it until it
/// drops. The peer is authenticated by TLS certificate pin (checked by the
/// caller) plus the link password carried in `PASS … TS 6`.
async fn establish_ts6<S>(
    stream: S,
    token: &str,
    expected_peer: &str,
    server: &Arc<Server>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    if !ts6::valid_sid(&server.info.sid) {
        bail!(
            "our SID {:?} is not TS6-shaped ([0-9][A-Z0-9][A-Z0-9]); cannot bridge",
            server.info.sid
        );
    }
    let (rd, wr) = tokio::io::split(stream);
    let mut reader = FramedRead::new(rd, IrcCodec::new(TS6_MAX_LINE + Limits::IRCV3_TAG_BYTES));
    let mut writer = FramedWrite::new(wr, IrcCodec::new(LINK_MAX_LINE));

    let _open = server.open_guard();
    let (sid, name, peer_desc, peer_caps) = tokio::time::timeout(
        LINK_HANDSHAKE_TIMEOUT,
        ts6_handshake(&mut reader, &mut writer, token, expected_peer, server),
    )
    .await
    .context("TS6 server handshake timed out")??;
    writer
        .send(
            Line::bare()
                .command("SVINFO")
                .param("6")
                .param("6")
                .param("0")
                .trailing(&now_unix().to_string())
                .build(),
        )
        .await?;

    // Loop prevention applies to bridged links too: the network stays a tree.
    let (tx, rx) = mpsc::channel::<Bytes>(LINK_SENDQ);
    let handle = LinkHandle::new(sid.clone(), name.clone(), peer_desc, tx).bridged();
    if let Err(reason) = server.try_register_link(handle.clone()) {
        let _ = writer
            .send(Line::bare().command("ERROR").trailing(&reason).build())
            .await;
        bail!("link refused: {reason}");
    }
    info!(event = "link.up", peer = %name, %sid, protocol = "ts6", "TS6 link established");
    server.snotice(
        crate::oper::Watch::Link,
        &format!("{name} ({sid}, TS6) linked"),
    );
    // The peer's burst JOINs reach local clients in one `netjoin` batch,
    // closed at its end-of-burst PING (or after NETJOIN_MAX at the latest).
    {
        let reference = server.begin_netjoin(&sid);
        let (server, sid) = (server.clone(), sid.clone());
        tokio::spawn(async move {
            tokio::time::sleep(NETJOIN_MAX).await;
            server.end_netjoin_ref(&sid, &reference);
        });
    }

    let ctx = Ts6Ctx {
        mapper: Arc::new(Mutex::new(UidMapper::default())),
        caps: Arc::new(peer_caps),
        services: Arc::new(server.services_of_link(&sid)),
    };
    server.announce_link_to_others(&handle);
    // The burst goes out first, whole: it never competes for the queue.
    let burst = server.burst_lines(&sid);
    let writing = tokio::spawn(ts6_link_writer(
        writer,
        burst,
        rx,
        server.clone(),
        ctx.clone(),
    ));
    // End-of-burst marker: TS6 peers use the post-burst PING as the boundary.
    server.send_to_link(
        &sid,
        LinkMessage::Ping {
            topic_ts: false,
            token: server.info.name.clone(),
        }
        .to_line(),
    );

    let shutdown = handle.shutdown_signal();
    let result = ts6_read_loop(&mut reader, &sid, server, &ctx, &shutdown).await;
    server.drop_link(&sid);
    drop(handle);
    finish_writer(writing, WRITER_GRACE).await;
    info!(event = "link.down", peer = %name, protocol = "ts6", "TS6 link down");
    server.snotice(crate::oper::Watch::Link, &link_down_text(&name, &result));
    result
}

/// Drain the mailbox to a TS6 peer: each queued native line is decoded and
/// re-encoded as TS6. The mailbox carries the exact same lines a ferrix peer
/// would receive, so every state producer stays protocol-agnostic.
async fn ts6_link_writer<W>(
    mut writer: FramedWrite<W, IrcCodec>,
    burst: Vec<Bytes>,
    mut rx: mpsc::Receiver<Bytes>,
    server: Arc<Server>,
    ctx: Ts6Ctx,
) where
    W: AsyncWrite + Unpin,
{
    let mut burst = burst.into_iter();
    ctx.mapper.lock().bursting = true;
    loop {
        if burst.len() == 0 {
            ctx.mapper.lock().bursting = false;
        }
        let Some(bytes) = next_line(&mut burst, &mut rx).await else {
            break;
        };
        let body = &bytes[..bytes.len().saturating_sub(2)]; // strip CRLF
        let Ok(parsed) = Message::parse_with(body, &LINK_LIMITS) else {
            continue;
        };
        let Some(msg) = LinkMessage::from_message(&parsed) else {
            continue;
        };
        let msg = ts6::with_accounts_there(msg, &ctx.services);
        let lines = {
            let mut mapper = ctx.mapper.lock();
            ts6::encode_outbound(&msg, &server, &mut mapper, &ctx.caps)
        };
        for line in lines {
            if writer.send(line).await.is_err() {
                return;
            }
        }
    }
    let _ = writer.close().await;
}

/// Take `uid` out of `channels` and tell the other links, one line a channel.
/// A TS6 user can be in any number of channels and leave them with one line,
/// so the lines go in blocks that have room held for them.
async fn relay_parts(
    server: &Arc<Server>,
    peer_sid: &str,
    uid: &str,
    channels: &[String],
    reason: &str,
) {
    for channels in channels.chunks(LINK_ROOM_LINES) {
        server
            .forward_reserved(peer_sid, channels.len(), || {
                channels
                    .iter()
                    .map(|channel| {
                        server.remote_part(channel, uid, reason);
                        LinkMessage::Spart {
                            channel: channel.clone(),
                            uid: uid.to_owned(),
                            reason: reason.to_owned(),
                        }
                        .to_line()
                    })
                    .collect()
            })
            .await;
    }
}

/// Apply an `SKICK` from `peer_sid` and relay it to the other links, in one
/// ordered step (see [`Server::relay_ordered`]): it cannot reach a link
/// ahead of the `SJOIN` that added the member it removes.
fn relay_skick(
    server: &Server,
    peer_sid: &str,
    channel: &str,
    source: &str,
    target: &str,
    reason: &str,
    raw: &Bytes,
) {
    server.relay_ordered(|| {
        server.remote_kick(channel, source, target, reason);
        server.forward_to_links(peer_sid, raw);
    });
}

/// Apply inbound TS6 messages to network state until the link closes,
/// forwarding each accepted change to other links re-encoded as native
/// [`LinkMessage`]s (multi-hop stays in sync across the bridge).
#[allow(clippy::too_many_lines)]
async fn ts6_read_loop<R>(
    reader: &mut FramedRead<R, IrcCodec>,
    peer_sid: &str,
    server: &Arc<Server>,
    ctx: &Ts6Ctx,
    shutdown: &tokio::sync::Notify,
) -> Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut keepalive = Keepalive::new();
    loop {
        // Never let this peer's lines outrun the other links' queues.
        keepalive.room(server, peer_sid).await;
        let frame = tokio::select! {
            biased;
            () = shutdown.notified() => {
                info!(%peer_sid, "TS6 link closed by local SQUIT");
                return Ok(());
            }
            frame = reader.next() => frame,
            // Last: only when the peer has sent nothing that waits here.
            _ = keepalive.tick.tick() => {
                keepalive.check(server, peer_sid)?;
                continue;
            }
        };
        let Some(frame) = frame else {
            return Ok(());
        };
        keepalive.heard();
        let frame = frame?;
        let Ok(parsed) = Message::parse_with(&frame, &TS6_LIMITS) else {
            continue;
        };
        let event = ts6::parse_ts6(&parsed).with_accounts_here(&ctx.services);
        if event.names_local_channel() {
            warn!(%peer_sid, "dropping TS6 frame about a server-local & channel");
            continue;
        }
        match event {
            Ts6In::Sid {
                name,
                sid,
                uplink,
                description,
            } => {
                let uplink = uplink.unwrap_or_else(|| peer_sid.to_owned());
                match server.accept_remote_server(
                    peer_sid,
                    RemoteServer {
                        sid: sid.clone(),
                        name: name.clone(),
                        uplink: uplink.clone(),
                        description: description.clone(),
                    },
                ) {
                    Ok(()) => server.forward_to_links(
                        peer_sid,
                        &LinkMessage::Sserver {
                            name,
                            sid,
                            uplink,
                            description,
                        }
                        .to_line(),
                    ),
                    Err(reason) => {
                        warn!(%peer_sid, %reason, "dropping TS6 link: topology cycle detected");
                        server.send_to_link(peer_sid, LinkMessage::Error { reason }.to_line());
                        break;
                    }
                }
            }
            Ts6In::Euid {
                sid,
                uid,
                nick,
                user,
                host,
                account,
                realname,
                umodes,
            } => {
                let sid = sid.unwrap_or_else(|| peer_sid.to_owned());
                // Same origin enforcement as native links: the uid must sit in
                // the claimed SID's namespace, routed via this peer.
                if !uid.starts_with(&sid) || !server.route_authorize(peer_sid, &sid) {
                    warn!(%peer_sid, %sid, %uid, "rejecting EUID with unauthorised origin");
                    continue;
                }
                let fwd = LinkMessage::Uid {
                    sid: sid.clone(),
                    uid: uid.clone(),
                    lamport: 0,
                    nick: nick.clone(),
                    user: user.clone(),
                    host: host.clone(),
                    account: account.clone().unwrap_or_else(|| "*".to_owned()),
                    realname: realname.clone(),
                }
                .to_line();
                let umodes = ts6::shared_umodes(&umodes);
                match server.accept_remote_user(RemoteUser {
                    server_sid: sid,
                    uid: uid.clone(),
                    nick,
                    user,
                    host,
                    account,
                    realname,
                    away: None,
                    oper: false,
                    invisible: false,
                    bot: false,
                    only_accounts: false,
                    of_server: false,
                    epoch: String::new(),
                }) {
                    Some(kill) => {
                        server.send_to_link(peer_sid, kill.to_line());
                    }
                    None => {
                        server.forward_to_links(peer_sid, &fwd);
                        if !umodes.is_empty() {
                            server.remote_umode(&uid, &umodes);
                            let msg = LinkMessage::Sumode { uid, flags: umodes };
                            server.forward_to_links(peer_sid, &msg.to_line());
                        }
                    }
                }
            }
            Ts6In::Nick { uid, nick } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    if server.remote_nick_change(&uid, &nick) {
                        server
                            .forward_to_links(peer_sid, &LinkMessage::Nick { uid, nick }.to_line());
                    }
                } else {
                    warn!(%peer_sid, %uid, "rejecting NICK with unauthorised origin");
                }
            }
            Ts6In::Quit { uid, reason } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_quit(&uid, &reason);
                    server.forward_to_links(peer_sid, &LinkMessage::Quit { uid, reason }.to_line());
                }
            }
            Ts6In::Sjoin {
                channel,
                ts,
                members,
                flags,
                args,
            } => {
                // One forwarded line per member, plus the modes: forwarded
                // as one block, with room held for all of it on each link
                // before the members join here (a per-line probe would let
                // the block overfill a slower link's queue, and a relay
                // that waits after the join would let a KICK overtake it).
                // The lines it will forward: unauthorised members are not
                // counted, so the slots held while applying are the slots
                // it fills (a member can only lose authorisation meanwhile,
                // which leaves a slot unused, never one short).
                let max_lines = members
                    .iter()
                    .filter(|(uid, _)| server.remote_uid_authorized(peer_sid, uid))
                    .count()
                    // The modes, and the topic of a channel that was younger.
                    + 2
                    // A registered channel's saved topic, modes and lists. A
                    // new one may be registered while this waits.
                    + server.saved_lines(&server.fold(&channel));
                let mut created = None;
                let mut revived = None;
                let joined: Vec<String> = members.iter().map(|(uid, _)| uid.clone()).collect();
                let mut settled = None;
                let mut restored = Vec::new();
                server
                    .forward_reserved(peer_sid, max_lines, || {
                        let mut forward = Vec::with_capacity(max_lines);
                        let before = server.channel_ts(&channel);
                        for (uid, prefix) in members {
                            if !server.remote_uid_authorized(peer_sid, &uid) {
                                warn!(%peer_sid, %uid, "rejecting SJOIN member with unauthorised origin");
                                continue;
                            }
                            let (op, voice) = (prefix.op, prefix.voice);
                            created = server.remote_join(&channel, &uid, prefix, ts).or(created.take());
                            forward.push(
                                LinkMessage::Sjoin {
                                    channel: channel.clone(),
                                    uid,
                                    op,
                                    voice,
                                    ts,
                                }
                                .to_line(),
                            );
                        }
                        // The servers behind us give up the topic with their
                        // younger channel. TS6 keeps it, and so do we.
                        if ts != 0 && ts < before {
                            forward.extend(server.topic_line(&channel));
                        }
                        let is_new = created.is_some();
                        let (mut flags, args) =
                            ts6::modes_to_ferrix(&flags, &args, &ctx.mapper.lock());
                        // A channel that is new here starts `+nt`; the peer's
                        // has just the modes it names.
                        let registered = server.is_channel_registered(&server.fold(&channel));
                        // New here and not registered: the modes below are all
                        // there is to say about it.
                        let created = created.filter(|_| registered);
                        if is_new && !registered {
                            let off: String = "nt".chars().filter(|c| !flags.contains(*c)).collect();
                            if !off.is_empty() {
                                flags = format!("{flags}-{off}");
                            }
                        }
                        // Registered here: its saved `-n`/`-t` hold against
                        // what solanum gives every new channel.
                        if let Some(channel) = &created {
                            let modes = channel.data.lock().modes.clone();
                            flags.retain(|c| match c {
                                'n' => modes.no_external,
                                't' => modes.topic_lock,
                                _ => true,
                            });
                        }
                        if !flags.is_empty() {
                            let outcome =
                                server.remote_burst_mode(peer_sid, &channel, ts, &flags, &args);
                            let msg = LinkMessage::Smode {
                                channel,
                                source: "*".to_owned(),
                                ts,
                                flags,
                                args,
                            };
                            match outcome {
                                BurstOutcome::Taken => forward.push(msg.to_line()),
                                BurstOutcome::Same => {}
                                BurstOutcome::Settled(msg) => {
                                    settled = Some(msg.to_line());
                                    forward.extend(settled.clone());
                                }
                            }
                        }
                        if let Some(channel) = created {
                            restored = server.created_channel_lines(&channel);
                            forward.extend(restored.iter().cloned());
                            revived = Some(channel);
                        }
                        forward
                    })
                    .await;
                for line in settled.into_iter().chain(restored) {
                    server.send_to_link(peer_sid, line);
                }
                if let Some(channel) = revived {
                    for uid in &joined {
                        server.hold_to_access_list(&channel, uid);
                    }
                }
            }
            Ts6In::Bmask {
                source,
                channel,
                ts,
                letter,
                masks,
            } => {
                if !ts6_actor(server, peer_sid, &source).0 {
                    warn!(%peer_sid, %source, "rejecting BMASK with unauthorised origin");
                    continue;
                }
                if !matches!(letter, 'b' | 'e' | 'I' | 'q') {
                    continue;
                }
                let (_, masks) = ts6::modes_to_ferrix(
                    &letter.to_string().repeat(masks.len()),
                    &masks,
                    &ctx.mapper.lock(),
                );
                // A quiet list is mutes in our ban list.
                let letter = if letter == 'q' { 'b' } else { letter };
                let max_lines = masks.len().div_ceil(6);
                server
                    .forward_reserved(peer_sid, max_lines, || {
                        masks
                            .chunks(6)
                            .filter_map(|masks| {
                                let flags = format!("+{}", letter.to_string().repeat(masks.len()));
                                let (flags, masks) =
                                    server.with_ends(&channel, &flags, masks.to_vec());
                                if masks.is_empty() {
                                    return None;
                                }
                                // Lists are joined: nothing to settle.
                                server.remote_burst_mode(peer_sid, &channel, ts, &flags, &masks);
                                let msg = LinkMessage::Smode {
                                    channel: channel.clone(),
                                    source: "*".to_owned(),
                                    ts,
                                    flags,
                                    args: masks,
                                };
                                Some(msg.to_line())
                            })
                            .collect()
                    })
                    .await;
            }
            Ts6In::Join { uid, channel, ts } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    let created = server.remote_join(&channel, &uid, MemberPrefix::default(), ts);
                    server.forward_to_links(
                        peer_sid,
                        &LinkMessage::Sjoin {
                            channel,
                            uid,
                            op: false,
                            voice: false,
                            ts,
                        }
                        .to_line(),
                    );
                    if let Some(channel) = created {
                        server.propagate_created_channel(&channel, Some(peer_sid));
                    }
                } else {
                    warn!(%peer_sid, %uid, "rejecting JOIN with unauthorised origin");
                }
            }
            Ts6In::Part {
                uid,
                channels,
                reason,
            } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    let channels = channels.split(',').filter(|c| !c.is_empty());
                    let channels: Vec<String> = channels.map(str::to_owned).collect();
                    relay_parts(server, peer_sid, &uid, &channels, &reason).await;
                }
            }
            Ts6In::PartAll { uid } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    let channels = server.channels_of_remote(&uid);
                    relay_parts(server, peer_sid, &uid, &channels, "").await;
                }
            }
            Ts6In::Msg {
                source,
                target,
                notice,
                text,
            } => {
                // From a user, or from a server (services speak as theirs).
                let (authorized, source) = ts6_actor(server, peer_sid, &source);
                if !authorized {
                    warn!(%peer_sid, %source, "rejecting message with unauthorised origin");
                    continue;
                }
                let mask = server.remote_source_mask(&source);
                if target.starts_with(['$', '=']) {
                    continue; // to all users of a server, or to a channel's ops only
                }
                if target.trim_start_matches(['@', '+']).starts_with('#') {
                    // Delivers locally and relays to other peers with members.
                    // TS6 carries no msgid/time; each server mints its own.
                    server.deliver_channel_message(
                        peer_sid, &mask, &target, notice, None, None, None, &text,
                    );
                } else {
                    // The target may be one of our aliased UIDs, a native UID,
                    // or (services convenience) a bare nick.
                    let ferrix_target = ctx.mapper.lock().to_ferrix(&target);
                    let target_nick = server.nick_of_uid(&ferrix_target).unwrap_or(target);
                    server.deliver_remote_message(
                        &mask,
                        &target_nick,
                        notice,
                        None,
                        None,
                        None,
                        &text,
                    );
                }
            }
            Ts6In::Tmode {
                source,
                channel,
                ts,
                flags,
                args,
            } => {
                let (authorized, state_source) = ts6_actor(server, peer_sid, &source);
                if !authorized {
                    warn!(%peer_sid, %source, "rejecting TMODE with unauthorised origin");
                    continue;
                }
                let (flags, args) = ts6::modes_to_ferrix(&flags, &args, &ctx.mapper.lock());
                server.relay_ordered(|| {
                    let (flags, args) = server.with_ends(&channel, &flags, args);
                    if flags.is_empty() {
                        return;
                    }
                    server.remote_mode(&channel, &state_source, ts, &flags, &args);
                    server.forward_to_links(
                        peer_sid,
                        &LinkMessage::Smode {
                            channel,
                            source: state_source,
                            ts,
                            flags,
                            args,
                        }
                        .to_line(),
                    );
                });
            }
            Ts6In::Kick {
                source,
                channel,
                target,
                reason,
            } => {
                let (authorized, state_source) = ts6_actor(server, peer_sid, &source);
                if !authorized {
                    warn!(%peer_sid, %source, "rejecting KICK with unauthorised origin");
                    continue;
                }
                let target = ctx.mapper.lock().to_ferrix(&target);
                server.relay_ordered(|| {
                    server.remote_kick(&channel, &state_source, &target, &reason);
                    server.forward_to_links(
                        peer_sid,
                        &LinkMessage::Skick {
                            channel,
                            source: state_source,
                            target,
                            reason,
                        }
                        .to_line(),
                    );
                });
            }
            Ts6In::Topic {
                source,
                channel,
                set,
                text,
            } => {
                let (authorized, source) = ts6_actor(server, peer_sid, &source);
                if !authorized {
                    warn!(%peer_sid, %source, "rejecting TOPIC with unauthorised origin");
                    continue;
                }
                let (set_by, set_at) = set.unwrap_or_else(|| {
                    let nick = server.nick_of_uid(&source);
                    (nick.unwrap_or_else(|| source.clone()), now_unix())
                });
                server.relay_ordered(|| {
                    server.remote_topic(&channel, &source, &set_by, set_at, &text);
                    server.forward_to_links(
                        peer_sid,
                        &LinkMessage::Stopic {
                            ts: server.channel_ts(&channel),
                            channel,
                            source,
                            set_by,
                            set_at,
                            text,
                        }
                        .to_line(),
                    );
                });
            }
            Ts6In::Tb {
                channel,
                set_at,
                set_by,
                text,
            } => {
                let _order = server.relay_order();
                let outcome = server.remote_burst_topic(peer_sid, &channel, &set_by, set_at, &text);
                let msg = LinkMessage::Stopic {
                    ts: server.channel_ts(&channel),
                    channel,
                    source: "*".to_owned(),
                    set_by,
                    set_at,
                    text,
                };
                relay_burst(server, peer_sid, outcome, &msg.to_line());
            }
            Ts6In::Away { uid, reason } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_away(&uid, reason.as_deref());
                    server
                        .forward_to_links(peer_sid, &LinkMessage::Saway { uid, reason }.to_line());
                }
            }
            Ts6In::Kill { target, reason } => {
                let uid = ctx.mapper.lock().to_ferrix(&target);
                if server.owns_local_uid(&uid) {
                    server.kill_by_uid(&uid, &reason);
                } else if server.remote_uid_authorized(peer_sid, &uid) {
                    server.kill_by_uid(&uid, &reason);
                    server.forward_to_links(peer_sid, &LinkMessage::Kill { uid, reason }.to_line());
                } else {
                    warn!(%peer_sid, %uid, "rejecting KILL with unauthorised origin");
                }
            }
            Ts6In::Login { uid, account } => {
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_account(&uid, account.as_deref());
                    server.forward_to_links(
                        peer_sid,
                        &LinkMessage::Saccount {
                            uid,
                            account: account.unwrap_or_else(|| "*".to_owned()),
                        }
                        .to_line(),
                    );
                }
            }
            Ts6In::Su {
                source,
                uid,
                account,
            } => {
                let uid = ctx.mapper.lock().to_ferrix(&uid);
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_account(&uid, account.as_deref());
                    let account = account.unwrap_or_else(|| "*".to_owned());
                    let msg = LinkMessage::Saccount { uid, account };
                    server.forward_to_links(peer_sid, &msg.to_line());
                } else if !ctx.services.is_empty() && server.trusts_services(peer_sid, &source) {
                    server.services_login(peer_sid, &source, &uid, account.as_deref());
                } else {
                    debug!(%peer_sid, %source, %uid, "ignoring SU from a server that is not in `services`");
                }
            }
            Ts6In::Umode { uid, flags } => {
                let flags = ts6::shared_umodes(&flags);
                if server.remote_uid_authorized(peer_sid, &uid) && !flags.is_empty() {
                    server.remote_umode(&uid, &flags);
                    server
                        .forward_to_links(peer_sid, &LinkMessage::Sumode { uid, flags }.to_line());
                }
            }
            Ts6In::Signon {
                uid,
                nick,
                user: username,
                host,
                account,
            } => {
                let Some(user) = server
                    .remote_user_by_uid(&uid)
                    .filter(|_| server.remote_uid_authorized(peer_sid, &uid))
                else {
                    warn!(%peer_sid, %uid, "rejecting SIGNON with unauthorised origin");
                    continue;
                };
                if user.nick != nick {
                    if !server.remote_nick_change(&uid, &nick) {
                        continue;
                    }
                    let msg = LinkMessage::Nick {
                        uid: uid.clone(),
                        nick,
                    };
                    server.forward_to_links(peer_sid, &msg.to_line());
                }
                if user.host != host || user.user != username {
                    let username = (user.user != username).then_some(username);
                    server.remote_chghost(&uid, &host, username.as_deref());
                    let msg = LinkMessage::Schghost {
                        uid: uid.clone(),
                        host,
                        user: username,
                    };
                    server.forward_to_links(peer_sid, &msg.to_line());
                }
                if user.account != account {
                    server.remote_account(&uid, account.as_deref());
                    let msg = LinkMessage::Saccount {
                        uid,
                        account: account.unwrap_or_else(|| "*".to_owned()),
                    };
                    server.forward_to_links(peer_sid, &msg.to_line());
                }
            }
            Ts6In::Wallops { source, text } => {
                // Trusted network-wide like KILL (the same model as a ferrix
                // link); the source is a display prefix, not a forgeable user.
                let mask = server.remote_source_mask(&source);
                server.remote_wallops(&mask, &text);
                server.forward_to_links(
                    peer_sid,
                    &LinkMessage::Swallops { source: mask, text }.to_line(),
                );
            }
            Ts6In::ChgHost { uid, host } => {
                let uid = ctx.mapper.lock().to_ferrix(&uid);
                if server.remote_uid_authorized(peer_sid, &uid) {
                    server.remote_chghost(&uid, &host, None);
                    server.forward_to_links(
                        peer_sid,
                        &LinkMessage::Schghost {
                            uid,
                            host,
                            user: None,
                        }
                        .to_line(),
                    );
                } else {
                    warn!(%peer_sid, %uid, "rejecting CHGHOST with unauthorised origin");
                }
            }
            Ts6In::Invite {
                source,
                target,
                channel,
            } => {
                let source = ctx.mapper.lock().to_ferrix(&source);
                let target = ctx.mapper.lock().to_ferrix(&target);
                if !server.remote_uid_authorized(peer_sid, &source) {
                    warn!(%peer_sid, %source, "rejecting INVITE with unauthorised origin");
                } else if server.owns_local_uid(&target) {
                    server.remote_invite(&source, &target, &channel);
                } else if let Some(user) = server.remote_user_by_uid(&target) {
                    server.send_towards(
                        &user.server_sid,
                        LinkMessage::Sinvite {
                            source,
                            target,
                            channel,
                        }
                        .to_line(),
                    );
                }
            }
            Ts6In::Save { uid } => {
                // The peer renamed a nick-collision loser to its UID; mirror it
                // or the two sides disagree about that user's nick forever.
                let uid = ctx.mapper.lock().to_ferrix(&uid);
                if server.remote_uid_authorized(peer_sid, &uid) {
                    if server.remote_nick_change(&uid, &uid) {
                        server.forward_to_links(
                            peer_sid,
                            &LinkMessage::Nick {
                                uid: uid.clone(),
                                nick: uid,
                            }
                            .to_line(),
                        );
                    }
                } else {
                    warn!(%peer_sid, %uid, "rejecting SAVE with unauthorised origin");
                }
            }
            Ts6In::Ping { origin } => {
                // TS6 peers end their burst with a PING.
                server.end_netjoin(peer_sid);
                server.send_to_link(peer_sid, LinkMessage::Pong { token: origin }.to_line());
            }
            Ts6In::Squit { sid, reason } => {
                if sid == peer_sid {
                    info!(%sid, %reason, "TS6 peer SQUIT");
                    break;
                }
                if server.route_owner(&sid).as_deref() == Some(peer_sid) {
                    info!(%sid, %reason, "downstream SQUIT (TS6)");
                    server.split_remote_server(&sid, "*.net *.split");
                    server
                        .forward_to_links(peer_sid, &LinkMessage::Squit { sid, reason }.to_line());
                } else {
                    warn!(%peer_sid, %sid, "rejecting SQUIT with unauthorised origin");
                }
            }
            Ts6In::Error { reason } => {
                warn!(%reason, "TS6 peer link error");
                break;
            }
            Ts6In::Unknown(cmd) => debug!(%cmd, "unhandled TS6 command"),
            Ts6In::Pass { .. }
            | Ts6In::Capab { .. }
            | Ts6In::Server { .. }
            | Ts6In::Svinfo { .. }
            | Ts6In::Ignore => {}
        }
    }
    Ok(())
}

/// Resolve a TS6 actor (the `source` of a `TMODE`, `KICK`, …) to
/// authorization plus the native state source: a server SID acting on this
/// link becomes that server's name, a user UID stays itself.
fn ts6_actor(server: &Server, peer_sid: &str, source: &str) -> (bool, String) {
    if ts6::valid_sid(source) {
        let authorized =
            source == peer_sid || server.route_owner(source).as_deref() == Some(peer_sid);
        // By name, as our own servers attribute a server's change: `*`
        // would mark it as burst state, to be merged instead of applied.
        let name = server.server_name_of_sid(source);
        (authorized, name.unwrap_or_else(|| "*".to_owned()))
    } else {
        (
            server.remote_uid_authorized(peer_sid, source),
            source.to_owned(),
        )
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::casemap::CaseMapping;
    use crate::state::{ClientEntry, Member, MemberPrefix, Outbound, ServerInfo};
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_stalled_link_writer_is_stopped_and_its_connection_closed() {
        // A peer that has stopped reading: the writer blocks on a full pipe.
        let (ours, mut peer) = tokio::io::duplex(1024);
        let (rd, wr) = tokio::io::split(ours);
        let writer = FramedWrite::new(wr, IrcCodec::new(LINK_MAX_LINE));
        let burst = vec![Bytes::from(format!("{}\r\n", "x".repeat(400))); 64];
        let (tx, rx) = mpsc::channel(4);
        let writing = tokio::spawn(link_writer(writer, burst, rx));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!writing.is_finished(), "the writer should be stuck");

        // The read loop has ended and dropped its half.
        drop(rd);
        let started = std::time::Instant::now();
        finish_writer(writing, Duration::from_millis(100)).await;
        assert!(started.elapsed() < Duration::from_secs(2));
        // The queue's sender stays alive (a lingering handle clone), yet the
        // connection still ends: the peer reads what was flushed, then EOF.
        let mut got = Vec::new();
        tokio::time::timeout(
            Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_end(&mut peer, &mut got),
        )
        .await
        .expect("the connection was left open")
        .unwrap();
        assert!(got.len() < 64 * 402);
        drop(tx);
    }

    fn test_server() -> Arc<Server> {
        Server::new(ServerInfo {
            name: "irc.a".to_owned(),
            sid: "1AA".to_owned(),
            network: "n".to_owned(),
            description: "test server".into(),
            icon: None,
            version: "v".to_owned(),
            created: "c".to_owned(),
            casemapping: CaseMapping::Ascii,
            chantypes: "#&+".to_owned(),
            motd: Vec::new(),
            history_len: 10,
            history_max_targets: 1000,
            max_channels: 50,
            cloak_key: None,
            sts: None,
        })
    }

    /// A link to `sid` whose burst is over on both sides, with bob (`<sid>1`)
    /// and eve (`<sid>2`) behind it, and what is sent to it.
    async fn linked(server: &Arc<Server>, sid: &str) -> mpsc::Receiver<Bytes> {
        linked_by(server, sid, "@topic-ts PING").await
    }

    /// [`linked`] to a server from before 1.17.
    async fn linked_to_old(server: &Arc<Server>, sid: &str) -> mpsc::Receiver<Bytes> {
        linked_by(server, sid, "PING").await
    }

    async fn linked_by(server: &Arc<Server>, sid: &str, ping: &str) -> mpsc::Receiver<Bytes> {
        let mut sent = bursting(server, sid);
        feed(
            server,
            sid,
            &format!(
                "UID {sid} {sid}1 0 bob{sid} u h * :r\nUID {sid} {sid}2 0 eve{sid} u h * :r\n\
                 {ping} :{sid}\nPONG :1AA"
            ),
        )
        .await;
        drained(&mut sent);
        sent
    }

    /// A link to `sid` that has just come up.
    fn bursting(server: &Arc<Server>, sid: &str) -> mpsc::Receiver<Bytes> {
        let (tx, sent) = mpsc::channel::<Bytes>(256);
        let name = format!("irc.{}", sid.to_lowercase());
        let link = LinkHandle::new(sid.to_owned(), name, "peer".to_owned(), tx);
        server.try_register_link(link).unwrap();
        sent
    }

    /// The peer `sid` sends `lines`, which are applied when this returns.
    async fn feed(server: &Arc<Server>, sid: &str, lines: &str) {
        let text = lines.replace('\n', "\r\n") + "\r\n";
        let mut reader = FramedRead::new(text.as_bytes(), IrcCodec::new(LINK_MAX_LINE));
        read_loop(&mut reader, sid, server, &tokio::sync::Notify::new())
            .await
            .unwrap();
    }

    fn drained(sent: &mut mpsc::Receiver<Bytes>) -> Vec<String> {
        std::iter::from_fn(|| sent.try_recv().ok())
            .map(|line| String::from_utf8(line.to_vec()).unwrap().trim().to_owned())
            .collect()
    }

    /// Each server that appears behind a peer is told, through that peer only,
    /// which of our users are bots of plugins.
    #[tokio::test]
    async fn a_new_server_is_told_of_our_plugin_bots() {
        let server = test_server();
        let mut near = linked(&server, "2BB").await;
        let mut other = linked(&server, "3CC").await;
        for (id, nick, of_server) in [(1, "warden", true), (2, "ann", false), (3, "new", true)] {
            let (entry, _rx) = ClientEntry::new(id, "127.0.0.1".to_owned(), 64);
            let mut d = entry.data.lock();
            (d.nick, d.of_server) = (nick.to_owned(), of_server);
            // (One is not registered yet: nobody knows it.)
            d.registered = nick != "new";
            drop(d);
            assert!(server.claim_nick(nick, &entry));
        }
        drained(&mut near);
        feed(&server, "2BB", "SSERVER irc.d 4DD 2BB :further").await;
        let bot = format!("SUMODE {} +S", server.local_uid(1));
        assert_eq!(drained(&mut near), [bot]);
        assert_eq!(drained(&mut other), ["SSERVER irc.d 4DD 2BB :further"]);
    }

    /// What a server behind an old peer says of its user can come before the
    /// burst of that peer introduces them. It counts then, here and further on.
    #[tokio::test]
    async fn modes_that_come_before_their_user_count() {
        let server = test_server();
        let mut other = linked(&server, "3CC").await;
        let _sent = bursting(&server, "2BB");
        feed(
            &server,
            "2BB",
            "SUMODE 4DDAAAAAA +S\nSUMODE 4DDAAAAAB +S\nSUMODE 4DDAAAAAB -S+i\n\
             SUMODE 3CC1 +S\nSSERVER irc.d 4DD 2BB :further",
        )
        .await;
        drained(&mut other);
        feed(
            &server,
            "2BB",
            "UID 4DD 4DDAAAAAA 0 warden u h * :r\nUID 4DD 4DDAAAAAB 0 ann u h * :r\n\
             UID 4DD 4DDAAAAAC 0 bob u h * :r",
        )
        .await;
        let is = |nick: &str| {
            let user = server.find_remote_user(&server.fold(nick)).unwrap();
            (user.of_server, user.invisible)
        };
        assert_eq!(is("warden"), (true, false));
        assert_eq!(is("ann"), (false, true));
        assert_eq!(is("bob"), (false, false));
        assert_eq!(is("bob3CC"), (false, false), "is not behind this peer");
        let modes: Vec<String> = drained(&mut other)
            .into_iter()
            .filter(|line| !line.starts_with("UID 4DDAAAAAC"))
            .collect();
        let at = |start: &str| modes.iter().position(|line| line.starts_with(start));
        for (uid, flags) in [("4DDAAAAAA", "+S"), ("4DDAAAAAB", "+S-S+i")] {
            let told = at(&format!("SUMODE {uid} {flags}"));
            assert!(told > at(&format!("UID 4DD {uid} ")), "{modes:?}");
        }
    }

    /// None of many bots is forgotten: nobody would tell us again.
    #[tokio::test]
    async fn modes_that_come_before_many_users_count() {
        let server = test_server();
        let _sent = bursting(&server, "2BB");
        let each = |line: &dyn Fn(usize) -> String| (0..1000).map(line).collect::<Vec<_>>();
        let modes = each(&|i| format!("SUMODE 4DD{i:06} +S")).join("\n");
        let users = each(&|i| format!("UID 4DD 4DD{i:06} 0 bot{i} u h * :r")).join("\n");
        feed(&server, "2BB", &modes).await;
        feed(&server, "2BB", &users).await;
        for i in 0..1000 {
            let bot = server.find_remote_user(&format!("bot{i}")).unwrap();
            assert!(bot.of_server, "{i}");
        }
    }

    /// They are kept while the peer bursts, for some users, and not for ever.
    #[tokio::test]
    async fn modes_without_a_user_are_limited() {
        let server = test_server();
        let _sent = bursting(&server, "2BB");
        let max = crate::state::MAX_EARLY_UMODES;
        for i in 0..max + 2 {
            let kept = server.keep_early_umodes("2BB", &format!("4DD{i:06}"), "+S");
            assert_eq!(kept, i < max, "{i}");
        }
        // Not for users who are known: ours, or those behind another peer.
        let _other = linked(&server, "3CC").await;
        let _new = bursting(&server, "5EE");
        let (ann, _rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        assert!(server.claim_nick("ann", &ann));
        for (what, known) in [("theirs", "3CC1".to_owned()), ("ours", server.local_uid(1))] {
            assert!(!server.keep_early_umodes("5EE", &known, "+S"), "{what}");
        }
        // More for the same one, up to a length.
        assert!(server.keep_early_umodes("2BB", "4DD000000", "-S"));
        assert!(!server.keep_early_umodes("2BB", "4DD000000", &"+".repeat(61)));
        assert_eq!(
            server.take_early_umodes("2BB", "4DD000000").as_deref(),
            Some("+S-S")
        );
        feed(&server, "2BB", "PING :2BB").await;
        assert_eq!(server.take_early_umodes("2BB", "4DD000001"), None);
        assert!(!server.keep_early_umodes("2BB", "4DD000001", "+S"));
    }

    /// What `#c` is like: creation time, modes, bans, topic, and the members
    /// with their status.
    fn state_of_c(server: &Server) -> String {
        let Some(channel) = server.find_channel("#c") else {
            return "none".to_owned();
        };
        let d = channel.data.lock();
        let (flags, args) = d.modes.render(true);
        let bans: Vec<&str> = d.bans.iter().map(|b| b.mask.as_str()).collect();
        let mut members: Vec<String> = d
            .remote_members
            .iter()
            .map(|(uid, m)| format!("{}{uid}", if m.prefix.op { "@" } else { "" }))
            .collect();
        members.sort();
        format!(
            "{} {flags} {args:?} {bans:?} {:?} {members:?}",
            d.created_at,
            d.topic.as_ref().map(|t| t.text.as_str()),
        )
    }

    /// Both servers change the same setting before they hear of the other's
    /// change. One of them says what it has in the end, once and only about
    /// that setting.
    #[tokio::test]
    async fn changes_that_cross_on_a_link_are_settled() {
        // What was set before, our change, theirs, and what the peer is told.
        for (before, ours, args, theirs, told) in [
            ("", "+l", &["45"][..], "+l 38", "+l 38"),
            ("", "+k", &["ours"], "+k theirs", "+k theirs"),
            ("+k old", "-k", &[], "+k theirs", "+k theirs"),
            ("+l 5", "+l", &["45"], "-l", "-l"),
            ("", "+m", &[], "-m", "-m"),
            ("+b *!*@x", "-b", &["*!*@x"], "+b *!*@x", "+b *!*@x"),
            ("", "+b", &["*!*@x"], "-b *!*@x", "-b *!*@x"),
            ("", "+v", &["eve2BB"], "-v 2BB2", "-v 2BB2"),
            // The same mask, however it is written.
            ("", "+b", &["*!*@foo"], "-b *!*@FOO", "-b *!*@FOO"),
            ("+b *!*@x", "-b", &["*!*@x"], "+b *!*@X", "+b *!*@X"),
            // Only what crossed, of all they changed.
            ("", "+l", &["45"], "+mlb 38 *!*@y", "+l 38"),
        ] {
            let server = test_server();
            let mut sent = linked(&server, "2BB").await;
            feed(&server, "2BB", "SJOIN #c 2BB1 o 100\nSJOIN #c 2BB2 - 100").await;
            if !before.is_empty() {
                feed(&server, "2BB", &format!("SMODE #c 2BB1 100 {before}")).await;
            }
            assert!(drained(&mut sent).is_empty(), "nothing has crossed yet");

            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            server.server_mode("#c", ours, &args);
            let lines = drained(&mut sent);
            assert_eq!(lines.len(), 2, "{lines:?}");
            assert_eq!(lines[1], "PING :settings:1");
            feed(&server, "2BB", &format!("SMODE #c 2BB1 100 {theirs}")).await;
            assert_eq!(
                drained(&mut sent),
                [format!("SMODE #c irc.a 100 {told}")],
                "{ours} and {theirs}"
            );

            // The peer has seen all of it: its next change has crossed nothing.
            feed(&server, "2BB", "PONG settings:1").await;
            assert_eq!(drained(&mut sent), ["PING :settings:2"]);
            feed(&server, "2BB", "PONG settings:2").await;
            feed(&server, "2BB", "SMODE #c 2BB1 100 +lk-m 7 new").await;
            assert!(drained(&mut sent).is_empty());
        }
    }

    /// Until the peer has seen our burst, all it changes may have crossed that.
    /// A ban it has in another spelling is there: it is not to be removed.
    #[tokio::test]
    async fn an_entry_in_another_spelling_is_the_same() {
        let server = test_server();
        let mut sent = bursting(&server, "2BB");
        let burst = "UID 2BB 2BB1 0 bob u h * :r\nSJOIN #c 2BB1 o 100\nPING :2BB";
        feed(&server, "2BB", burst).await;
        server.server_mode("#c", "+b", &["*!*@foo".to_owned()]);
        drained(&mut sent);
        feed(&server, "2BB", "SMODE #c 2BB1 100 +b *!*@FOO").await;
        assert_eq!(drained(&mut sent), ["SMODE #c irc.a 100 +b *!*@foo"]);
    }

    /// Topics, set and cleared, from a user two servers away.
    #[tokio::test]
    async fn topics_that_cross_on_a_link_are_settled() {
        for (ours, theirs, told) in [
            (
                "7 :ours",
                "9 :theirs",
                "@ts=100 STOPIC #c irc.a eve 9 :theirs",
            ),
            // Not the newer one: that both have taken the peer's is enough.
            (
                "9 :ours",
                "7 :theirs",
                "@ts=100 STOPIC #c irc.a eve 7 :theirs",
            ),
        ] {
            let server = test_server();
            let mut sent = linked(&server, "2BB").await;
            let _other = linked(&server, "3DD").await;
            feed(&server, "2BB", "SJOIN #c 2BB1 o 100").await;
            feed(&server, "3DD", "SJOIN #c 3DD1 - 100").await;
            feed(&server, "3DD", &format!("STOPIC #C 3DD1 bob {ours}")).await;
            drained(&mut sent);
            feed(&server, "2BB", &format!("STOPIC #c 2BB1 eve {theirs}")).await;
            assert_eq!(drained(&mut sent), [told]);
        }

        let server = test_server();
        let mut sent = linked(&server, "2BB").await;
        let _other = linked(&server, "3DD").await;
        feed(&server, "2BB", "SJOIN #c 2BB1 o 100").await;
        feed(&server, "3DD", "STOPIC #c 3DD1 bob 7 :ours").await;
        drained(&mut sent);
        feed(&server, "2BB", "STOPIC #c 2BB1 eve 9 :").await;
        let told = drained(&mut sent);
        assert!(
            told.len() == 1
                && told[0].starts_with("@ts=100 STOPIC #c irc.a irc.a ")
                && told[0].ends_with(" :"),
            "{told:?}"
        );
    }

    /// The side of a link where the smallest SID of the network is settles,
    /// also if that server is further away. If each link had its own rule,
    /// two servers behind a third could correct each other for ever.
    #[tokio::test]
    async fn what_is_settled_travels_away_from_the_smallest_sid() {
        let server = test_server();
        let mut two = linked(&server, "2BB").await;
        let mut three = linked(&server, "3DD").await;
        feed(&server, "2BB", "SJOIN #c 2BB1 o 100").await;
        feed(&server, "3DD", "SJOIN #c 3DD1 o 100").await;
        let mut settles = async |limits: [u32; 3]| {
            let [ours, second, third] = limits;
            server.server_mode("#c", "+l", &[ours.to_string()]);
            drained(&mut two);
            drained(&mut three);
            feed(&server, "2BB", &format!("SMODE #c 2BB1 100 +l {second}")).await;
            let settled =
                |sent: &[String], limit| sent.contains(&format!("SMODE #c irc.a 100 +l {limit}"));
            let two_told = settled(&drained(&mut two), second);
            drained(&mut three);
            feed(&server, "3DD", &format!("SMODE #c 3DD1 100 +l {third}")).await;
            (two_told, settled(&drained(&mut three), third))
        };
        // Ours is the smallest.
        assert_eq!(settles([1, 2, 3]).await, (true, true));
        // A smaller one comes up behind 2BB, though 2BB is greater than us.
        feed(&server, "2BB", "SSERVER irc.y 0YY 2BB :y").await;
        assert_eq!(settles([4, 5, 6]).await, (false, true));
        feed(&server, "2BB", "SSERVER irc.x 0XX 0YY :x\nSQUIT 0YY :gone").await;
        assert_eq!(settles([7, 8, 9]).await, (true, true));
    }

    /// Nothing is said by the side that does not settle.
    #[tokio::test]
    async fn a_peer_with_the_smallest_sid_is_not_corrected() {
        let server = test_server();
        let mut sent = linked(&server, "0ZZ").await;
        feed(&server, "0ZZ", "SJOIN #c 0ZZ1 o 100").await;
        server.server_mode("#c", "+l", &["45".to_owned()]);
        drained(&mut sent);
        feed(&server, "0ZZ", "SMODE #c 0ZZ1 100 +l 38").await;
        assert!(drained(&mut sent).is_empty());
        assert_eq!(state_of_c(&server), "100 +ntl [\"38\"] [] None [\"@0ZZ1\"]");
    }

    /// A TS6 server is not asked whether it has seen a change.
    #[tokio::test]
    async fn a_ts6_peer_is_not_asked_about_changes() {
        let server = test_server();
        let (tx, mut sent) = mpsc::channel::<Bytes>(256);
        let mut link = LinkHandle::new("42X".to_owned(), "irc.x".to_owned(), String::new(), tx);
        link.ts6 = true;
        server.try_register_link(link).unwrap();
        let _other = linked(&server, "2BB").await;
        feed(
            &server,
            "2BB",
            "SJOIN #c 2BB1 o 100\nSMODE #c 2BB1 100 +l 5",
        )
        .await;
        let lines = drained(&mut sent);
        assert!(lines.iter().any(|l| l.contains("+l 5")), "{lines:?}");
        assert!(!lines.iter().any(|l| l.starts_with("PING")), "{lines:?}");
    }

    /// Our burst says `+l 5`; the peer's user takes the limit away before the
    /// peer has read it, so the peer gets it back from the burst.
    #[tokio::test]
    async fn a_change_that_crosses_our_burst_is_settled() {
        let server = test_server();
        let _other = linked(&server, "3DD").await;
        feed(
            &server,
            "3DD",
            "SJOIN #c 3DD1 o 100\nSMODE #c 3DD1 100 +l 5",
        )
        .await;
        let mut sent = bursting(&server, "2BB");
        let burst = "UID 2BB 2BB1 0 bob u h * :r\nSJOIN #c 2BB1 o 100\nSMODE #c * 100 +ntl 5";
        feed(&server, "2BB", burst).await;
        feed(&server, "2BB", "PING :2BB").await;
        // Merging is enough for the bursts themselves.
        assert_eq!(drained(&mut sent), ["PONG :2BB"]);
        feed(&server, "2BB", "SMODE #c 2BB1 100 -l").await;
        assert_eq!(drained(&mut sent)[0], "SMODE #c irc.a 100 -l");
        feed(
            &server,
            "2BB",
            "PONG :1AA\nPONG settings:1\nSMODE #c 2BB1 100 +l 6",
        )
        .await;
        assert!(drained(&mut sent).is_empty());
    }

    /// Everybody on the peer's side of `#c` loses a nick collision, so the
    /// peer drops its `#c`. What it had burst before must not live on here.
    #[tokio::test]
    async fn the_burst_of_a_channel_whose_members_all_collided_is_void() {
        let burst = "SJOIN #c 2BB7 o 90\nSTOPIC #c * bob 5 :theirs\n\
                     SMODE #c * 90 +ntsl 5\nSMODE #c * 90 +b *!*@x\nSINVITE * dave #c";
        let ours = |server: &Arc<Server>| {
            let mut sent = bursting(server, "0ZZ");
            let server = server.clone();
            async move {
                feed(
                    &server,
                    "0ZZ",
                    "UID 0ZZ 0ZZ1 0 bob u h * :r\nSJOIN #c 0ZZ1 o 100\nPING :0ZZ",
                )
                .await;
                drained(&mut sent);
                sent
            }
        };
        let server = test_server();
        let mut other = ours(&server).await;
        let _peer = bursting(&server, "2BB");
        feed(&server, "2BB", "UID 2BB 2BB7 0 bob u h * :r").await;
        feed(&server, "2BB", burst).await;
        assert_eq!(state_of_c(&server), "100 +nt [] [] None [\"@0ZZ1\"]");
        let invited = |server: &Server| {
            let channel = server.find_channel("#c").unwrap();
            let d = channel.data.lock();
            d.invited.contains_key("dave")
        };
        assert!(!invited(&server));
        let told = drained(&mut other);
        assert!(!told.iter().any(|l| l.contains("#c")), "{told:?}");

        // One of them made it: the channel is there on both sides, and theirs
        // is the older one.
        let server = test_server();
        let _other = ours(&server).await;
        let _peer = bursting(&server, "2BB");
        feed(
            &server,
            "2BB",
            "UID 2BB 2BB7 0 bob u h * :r\nUID 2BB 2BB8 0 eve u h * :r\nSJOIN #c 2BB8 - 90",
        )
        .await;
        feed(&server, "2BB", burst).await;
        assert_eq!(
            state_of_c(&server),
            "90 +nstl [\"5\"] [\"*!*@x\"] Some(\"theirs\") [\"0ZZ1\", \"2BB8\"]"
        );
        assert!(invited(&server));
    }

    /// The peer knew that somebody of ours loses the nick before it read our
    /// burst, so it ignored our `#c`. We learn it after its burst, when both
    /// are merged: the peer has to hear what came out.
    #[tokio::test]
    async fn a_collision_after_the_burst_restates_the_channel() {
        // By a nick change, by a KILL, and by one for a user of another server.
        for (lost, seen) in [
            ("NICK 2BB1 bob3DD", false),
            ("KILL 1AA1 :Nick collision", false),
            ("KILL 3DD1 :Nick collision", false),
            // The peer has read our burst before: nothing was ignored.
            ("NICK 2BB1 bob3DD", true),
            ("KILL 1AA1 :Nick collision", true),
        ] {
            let server = test_server();
            let _side = linked(&server, "3DD").await;
            let ours = "SJOIN #c 3DD1 o 90\nSMODE #c 3DD1 90 +k key\nSJOIN #alone 3DD1 o 90";
            feed(&server, "3DD", ours).await;
            let zed = ts6_local(&server, 1, "zed");
            for name in ["#c", "#alone-too"] {
                let (channel, _) = server.get_or_create_channel(name, name);
                let prefix = MemberPrefix::default();
                let entry = zed.clone();
                channel
                    .data
                    .lock()
                    .members
                    .insert(1, Member { entry, prefix });
                zed.data.lock().channels.insert(name.to_owned());
            }
            let mut peer = bursting(&server, "2BB");
            let burst = "UID 2BB 2BB1 0 ann u h * :r\nSJOIN #c 2BB1 o 100\nPING :2BB";
            feed(&server, "2BB", burst).await;
            if seen {
                feed(&server, "2BB", "PONG :1AA").await;
            }
            drained(&mut peer);
            feed(&server, "2BB", lost).await;
            let told = drained(&mut peer);
            let restated = told
                .iter()
                .any(|l| l.starts_with("SMODE #c * 90 +") && l.ends_with("k key *"));
            assert_eq!(restated, !seen, "{lost}: {told:?}");
            // Nobody is left in this one but the user who goes.
            assert!(!told.iter().any(|l| l.contains("#alone")), "{told:?}");
        }
    }

    /// bob is the last to leave `#c` here while eve, two servers away, joins
    /// it: for them it was never empty, so it is what it was.
    #[tokio::test]
    async fn a_channel_dropped_while_somebody_joined_it_comes_back() {
        for rejoined in [false, true] {
            let server = test_server();
            let mut near = linked(&server, "2BB").await;
            let mut far = linked(&server, "3DD").await;
            feed(
                &server,
                "2BB",
                "SJOIN #c 2BB1 o 100\nSTOPIC #c 2BB1 bob 7 :kept\nSMODE #c 2BB1 100 +lb-n 5 *!*@x",
            )
            .await;
            feed(&server, "2BB", "SPART #c 2BB1 :bye").await;
            assert_eq!(state_of_c(&server), "none");
            if rejoined {
                // A new channel, even in the same second.
                let (channel, created, _guard) = server.begin_join("#c", "#c");
                assert!(created);
                channel.data.lock().created_at = 101;
                feed(&server, "2BB", "SJOIN #c 2BB1 o 101").await;
            }
            drained(&mut near);
            drained(&mut far);
            feed(&server, "3DD", "SJOIN #c 3DD1 - 100").await;
            let bob = if rejoined { "\"2BB1\", " } else { "" };
            assert_eq!(
                state_of_c(&server),
                format!("100 +tl [\"5\"] [\"*!*@x\"] Some(\"kept\") [{bob}\"3DD1\"]")
            );
            // Whoever dropped it, too, gets it back from us.
            for (sent, relayed) in [(&mut near, 1), (&mut far, 0)] {
                let mut told = drained(sent);
                told.retain(|l| !l.starts_with("PING"));
                assert_eq!(
                    told[relayed..],
                    [
                        "@ts=100 STOPIC #c * bob 7 :kept",
                        "SMODE #c * 100 +tl-n 5",
                        "SMODE #c * 100 +b *!*@x"
                    ]
                );
            }
        }
    }

    /// A channel nobody was joining is gone: the next one is new, and younger
    /// than it by its creation time alone.
    #[tokio::test]
    async fn a_channel_dropped_for_good_does_not_come_back() {
        let server = test_server();
        let _peer = linked(&server, "2BB").await;
        let soon = crate::state::now_unix() + 50;
        feed(
            &server,
            "2BB",
            &format!("SJOIN #c 2BB1 o {soon}\nSTOPIC #c 2BB1 bob 7 :old\nSPART #c 2BB1 :bye"),
        )
        .await;
        for (at, get) in [(1, true), (2, false)] {
            let channel = if get {
                server.get_or_create_channel("#c", "#c").0
            } else {
                server.begin_join("#c", "#c").0
            };
            let d = channel.data.lock();
            assert_eq!((d.created_at, d.topic.is_none()), (soon + at, true));
            drop(d);
            server.reap_channel("#c");
        }
        // A burst brings the channel as it is there now, not as it was here.
        let _late = bursting(&server, "3DD");
        feed(
            &server,
            "3DD",
            &format!("UID 3DD 3DD1 0 eve u h * :r\nSJOIN #c 3DD1 - {soon}"),
        )
        .await;
        assert_eq!(
            state_of_c(&server),
            format!("{soon} +nt [] [] None [\"3DD1\"]")
        );
    }

    /// Both servers create `#c` at the same time, and the peer's is older:
    /// ours becomes a new channel of that age, not one without `+nt`. The
    /// peer is told, for it may have dropped its own already.
    #[tokio::test]
    async fn the_younger_of_two_new_channels_becomes_the_older() {
        let server = test_server();
        let mut peer = linked(&server, "2BB").await;
        let _other = linked(&server, "3DD").await;
        feed(&server, "3DD", "SJOIN #c 3DD1 o 101").await;
        drained(&mut peer);
        feed(&server, "2BB", "SJOIN #c 2BB1 o 100").await;
        assert_eq!(
            state_of_c(&server),
            "100 +nt [] [] None [\"3DD1\", \"@2BB1\"]"
        );
        // Nobody has set these.
        assert_eq!(drained(&mut peer)[0], "SMODE #c * 100 +nt *");
    }

    /// `#c`, registered here, was dropped while somebody joined a new one of
    /// that name elsewhere, which comes back from the registration. Then a
    /// peer says that the first one lives on there. It is what it was, and so
    /// is its registration.
    #[tokio::test]
    async fn a_registered_channel_gives_way_to_what_it_was() {
        for older in [
            "SMODE #c * 100 +nt *",
            "SMODE #c * 100 +",
            "SMODE #c 3DD2 100 +v 3DD2",
            "SJOIN #c 3DD1 - 100",
        ] {
            let server = test_server();
            let _near = linked(&server, "2BB").await;
            let mut far = linked(&server, "3DD").await;
            feed(&server, "2BB", "SJOIN #c 2BB1 o 100").await;
            assert!(server.register_channel("#c", "alice"));
            feed(
                &server,
                "2BB",
                "SMODE #c 2BB1 100 +ms-nt\nSMODE #c 2BB1 100 +b *!*@x\nSPART #c 2BB1 :bye",
            )
            .await;
            assert_eq!(state_of_c(&server), "none");
            feed(&server, "3DD", "SJOIN #c 3DD2 o 105").await;
            assert_eq!(
                state_of_c(&server),
                "105 +ms [] [\"*!*@x\"] None [\"3DD2\"]"
            );
            drained(&mut far);
            feed(&server, "3DD", older).await;
            let state = state_of_c(&server);
            assert!(
                state.starts_with("100 +ms [] [\"*!*@x\"] None "),
                "{older}: {state}"
            );
            let saved = server.channel_registration("#c").unwrap();
            assert_eq!((saved.created_at, saved.lists.bans.len()), (100, 1));
            // Who dropped it, too, gets it back from us.
            let told = drained(&mut far);
            for line in ["SMODE #c * 100 +ms-nt", "SMODE #c * 100 +b *!*@x"] {
                assert!(told.iter().any(|l| l == line), "{older}: {told:?}");
            }
        }
    }

    /// A channel that came back and was dropped again is remembered as it was
    /// the last time.
    #[tokio::test]
    async fn a_channel_dropped_twice_comes_back_as_it_was_last() {
        let server = test_server();
        let _peer = linked(&server, "2BB").await;
        let _far = linked(&server, "3DD").await;
        feed(&server, "2BB", "SJOIN #c 2BB1 o 100").await;
        assert!(server.register_channel("#c", "alice"));
        feed(&server, "2BB", "SPART #c 2BB1 :bye").await;
        {
            // Somebody here is back for a moment.
            let (_channel, created, _guard) = server.begin_join("#c", "#c");
            assert!(created);
            feed(&server, "2BB", "SMODE #c irc.2bb 100 +m-nt").await;
        }
        assert_eq!(state_of_c(&server), "none");
        feed(&server, "3DD", "SJOIN #c 3DD1 - 100").await;
        assert_eq!(state_of_c(&server), "100 +m [] [] None [\"3DD1\"]");
    }

    /// Somebody joins a channel the peer has just made, which is older here.
    /// The next servers hear of the older one alone, and the peer, which may
    /// have dropped it by now, that it lives on.
    #[tokio::test]
    async fn a_younger_channel_is_told_of_the_older() {
        let server = test_server();
        let mut peer = linked(&server, "2BB").await;
        let mut far = linked(&server, "3DD").await;
        feed(
            &server,
            "3DD",
            "SJOIN #c 3DD1 o 100\nSMODE #c 3DD1 100 +m-n",
        )
        .await;
        drained(&mut peer);
        drained(&mut far);
        feed(&server, "2BB", "SJOIN #c 2BB1 o 101").await;
        assert_eq!(drained(&mut far)[0], "SJOIN #c 2BB1 - 100");
        assert_eq!(drained(&mut peer)[0], "SMODE #c * 100 +mt-n");
        // Of the same age: nothing to say.
        feed(&server, "2BB", "SJOIN #c 2BB2 o 100").await;
        assert_eq!(drained(&mut far)[0], "SJOIN #c 2BB2 o 100");
        assert_eq!(drained(&mut peer), Vec::<String>::new());
    }

    /// Two channels of one name have a topic each. The older channel's stays,
    /// whichever was set last and whichever line comes first, also if the
    /// older one was dropped here and comes back. If it has none, there is none.
    #[tokio::test]
    async fn a_topic_goes_with_its_channel() {
        for dropped in [false, true] {
            for theirs in ["", "bob 5 :theirs", "bob 12 :theirs"] {
                for topic_first in [true, false] {
                    let server = test_server();
                    let mut peer = linked(&server, "2BB").await;
                    let mut far = linked(&server, "3DD").await;
                    let mut old = linked_to_old(&server, "4EE").await;
                    let topic = |source: &str| match theirs {
                        "" => "PING :x".to_owned(),
                        theirs => format!("@ts=100 STOPIC #c {source} {theirs}"),
                    };
                    if dropped {
                        let set = topic("2BB1");
                        let lines = format!("SJOIN #c 2BB1 o 100\n{set}\nSPART #c 2BB1 :bye");
                        feed(&server, "2BB", &lines).await;
                    }
                    let ours = "SJOIN #c 3DD1 o 105\n@ts=105 STOPIC #c 3DD1 eve 9 :ours";
                    feed(&server, "3DD", ours).await;
                    for link in [&mut peer, &mut far, &mut old] {
                        drained(link);
                    }
                    let mut lines = [topic("*"), "SMODE #c * 100 +m".to_owned()];
                    if dropped {
                        // Only we know that topic.
                        lines[0] = "PING :x".to_owned();
                    }
                    if !topic_first {
                        lines.reverse();
                    }
                    feed(&server, "2BB", &lines.join("\n")).await;
                    let state = state_of_c(&server);
                    let case = format!("{dropped} {theirs} {topic_first}: {state}");
                    assert!(state.starts_with("100 +m"), "{case}");
                    let stays = if theirs.is_empty() {
                        "None"
                    } else {
                        "Some(\"theirs\")"
                    };
                    assert!(state.contains(stays), "{case}");
                    // An older server would keep the topic we gave up.
                    let told = drained(&mut old);
                    let last = told.iter().rfind(|l| l.contains("STOPIC")).unwrap();
                    let end = theirs.split(':').nth(1).unwrap_or_default();
                    assert!(last.ends_with(&format!(":{end}")), "{case}: {told:?}");
                    let ours = "STOPIC #c irc.a ";
                    assert!(told.iter().any(|l| l.contains(ours)), "{case}: {told:?}");
                    // A late one from the younger channel is void.
                    drained(&mut peer);
                    feed(&server, "3DD", "@ts=105 STOPIC #c 3DD1 eve 99 :late").await;
                    assert_eq!(state_of_c(&server), state, "{case}");
                    assert_eq!(drained(&mut peer), [""; 0], "{case}");
                }
            }
        }
    }

    /// A server from before 1.17 does not give up a topic. The one set last
    /// stays on both sides then, and the servers behind us hear of it.
    #[tokio::test]
    async fn an_older_server_keeps_the_topic_of_a_younger_channel() {
        for (theirs, stays) in [(5, "ours"), (12, "theirs")] {
            for topic_first in [true, false] {
                let server = test_server();
                let mut peer = linked_to_old(&server, "2BB").await;
                let mut far = linked(&server, "3DD").await;
                let ours = "SJOIN #c 3DD1 o 105\n@ts=105 STOPIC #c 3DD1 eve 9 :ours";
                feed(&server, "3DD", ours).await;
                drained(&mut peer);
                drained(&mut far);
                // It passes on the age some other server gave a topic.
                let mut lines = [
                    format!("@ts=100 STOPIC #c * bob {theirs} :theirs"),
                    "SMODE #c * 100 +m".to_owned(),
                ];
                if !topic_first {
                    lines.reverse();
                }
                feed(&server, "2BB", &lines.join("\n")).await;
                let state = state_of_c(&server);
                let case = format!("{theirs} {topic_first}: {state}");
                assert!(state.starts_with("100 +m"), "{case}");
                assert!(state.contains(&format!("Some(\"{stays}\")")), "{case}");
                let told = drained(&mut far);
                let last = told.iter().rfind(|l| l.contains("STOPIC")).unwrap();
                assert!(last.starts_with("@ts=100 STOPIC #c * "), "{case}: {told:?}");
                assert!(last.ends_with(stays), "{case}: {told:?}");
                // Whatever it says of a topic's age does not count.
                feed(&server, "2BB", "@ts=105 STOPIC #c 2BB1 bob 20 :new").await;
                assert!(state_of_c(&server).contains("new"), "{case}");
                assert_eq!(drained(&mut far), ["@ts=100 STOPIC #c 2BB1 bob 20 :new"]);
            }
        }
    }

    /// Somebody changes a channel far away before hearing that the last member
    /// here left. If the channel lives on, it comes back with that change.
    #[tokio::test]
    async fn a_dropped_channel_comes_back_with_what_was_changed_since() {
        for (late, state) in [
            (
                "SMODE #c 3DD2 100 +mb *!*@x",
                "+mnt [] [\"*!*@x\"] Some(\"old\")",
            ),
            (
                "SMODE #c irc.3dd 100 +l-t 5",
                "+nl [\"5\"] [] Some(\"old\")",
            ),
            ("SMODE #c * 100 +m *", "+mnt [] [] Some(\"old\")"),
            (
                "@ts=100 STOPIC #c 3DD2 eve 3 :new",
                "+nt [] [] Some(\"new\")",
            ),
            ("@ts=100 STOPIC #c 3DD2 eve 9 :", "+nt [] [] None"),
            // Restated, so the one set last stays.
            ("@ts=100 STOPIC #c * eve 3 :new", "+nt [] [] Some(\"old\")"),
            ("@ts=100 STOPIC #c * eve 9 :new", "+nt [] [] Some(\"new\")"),
            // Of another channel of that name, or one of unknown age.
            ("SMODE #c 3DD2 99 +m", "+nt [] [] Some(\"old\")"),
            ("STOPIC #c 3DD2 eve 9 :new", "+nt [] [] Some(\"old\")"),
            // Of somebody who left, or by somebody who is not there.
            ("SMODE #c 3DD2 100 +o 3DD1", "+nt [] [] Some(\"old\")"),
            ("SMODE #c 4EE1 100 +m", "+nt [] [] Some(\"old\")"),
        ] {
            let server = test_server();
            let _peer = linked(&server, "2BB").await;
            let _far = linked(&server, "3DD").await;
            let mut behind = linked(&server, "4EE").await;
            let before = "SJOIN #c 2BB1 o 100\nSMODE #c 2BB1 100 +nt\n\
                          @ts=100 STOPIC #c 2BB1 bob 7 :old\nSPART #c 2BB1 :bye";
            feed(&server, "2BB", before).await;
            drained(&mut behind);
            feed(&server, "3DD", late).await;
            assert_eq!(state_of_c(&server), "none", "{late}");
            // Others may still have the channel, so it is passed on as it is.
            let told = drained(&mut behind);
            let passed_on = told.iter().any(|l| l == late);
            assert_eq!(passed_on, !late.contains("4EE1"), "{late}: {told:?}");
            feed(&server, "3DD", "SJOIN #c 3DD1 - 100").await;
            let expected = format!("100 {state} [\"3DD1\"]");
            assert_eq!(state_of_c(&server), expected, "{late}");
        }
    }

    /// What is remembered of a dropped channel stays within bounds.
    #[tokio::test]
    async fn changes_of_a_dropped_channel_are_limited() {
        let server = test_server();
        let _peer = linked(&server, "2BB").await;
        feed(&server, "2BB", "SJOIN #c 2BB1 o 100\nSPART #c 2BB1 :bye").await;
        let lines: Vec<_> = (0..99)
            .map(|n| format!("SMODE #c 2BB1 100 +b *!*@{n}"))
            .collect();
        feed(&server, "2BB", &lines.join("\n")).await;
        feed(&server, "2BB", "SJOIN #c 2BB1 - 100").await;
        let channel = server.find_channel("#c").unwrap();
        assert_eq!(channel.data.lock().bans.len(), 64);
    }

    /// A peer whose channel is younger than ours changes its topic before it
    /// has heard of ours. It is told what the topic is.
    #[tokio::test]
    async fn a_topic_of_a_younger_channel_is_answered_with_ours() {
        // Whether the peer has read our burst: until then the change counts.
        for (seen, answer) in [
            (true, "@ts=100 STOPIC #c * eve 7 :ours"),
            (false, "@ts=100 STOPIC #c * bob 9 :theirs"),
        ] {
            let server = test_server();
            let _far = linked(&server, "3DD").await;
            let ours = "SJOIN #c 3DD1 o 100\n@ts=100 STOPIC #c 3DD1 eve 7 :ours";
            feed(&server, "3DD", ours).await;
            let mut peer = bursting(&server, "2BB");
            let burst = "UID 2BB 2BB1 0 bob u h * :r\n@topic-ts PING :2BB";
            feed(&server, "2BB", burst).await;
            if seen {
                feed(&server, "2BB", "PONG :1AA").await;
            }
            drained(&mut peer);
            feed(&server, "2BB", "@ts=105 STOPIC #c 2BB1 bob 9 :theirs").await;
            let told = drained(&mut peer);
            let last = told.iter().rfind(|l| l.contains("STOPIC"));
            assert_eq!(last.map(String::as_str), Some(answer), "{told:?}");
            // It has the older channel now, so there is nothing to answer.
            feed(&server, "2BB", "@ts=100 STOPIC #c 2BB1 bob 9 :theirs").await;
            let told = drained(&mut peer);
            assert!(!told.iter().any(|l| l.contains("STOPIC #c * ")), "{told:?}");
        }
    }

    /// A peer may drop a channel right after its burst, and come back to it by
    /// ours: so it is told of the topic we took from it, if others have it, too.
    #[tokio::test]
    async fn a_topic_taken_from_a_burst_is_confirmed() {
        for shared in [true, false] {
            let server = test_server();
            let _far = linked(&server, "3DD").await;
            if shared {
                feed(&server, "3DD", "SJOIN #c 3DD1 o 100").await;
            }
            let mut peer = bursting(&server, "2BB");
            drained(&mut peer);
            let burst = "UID 2BB 2BB1 0 bob u h * :r\nSJOIN #c 2BB1 o 100\n\
                         @ts=100 STOPIC #c * bob 9 :theirs";
            feed(&server, "2BB", burst).await;
            let told = drained(&mut peer);
            let confirmed = told
                .iter()
                .any(|l| l == "@ts=100 STOPIC #c * bob 9 :theirs");
            assert_eq!(confirmed, shared, "{told:?}");
        }
        // Only then: later, the peer knows what it has.
        let server = test_server();
        let _far = linked(&server, "3DD").await;
        let mut peer = linked(&server, "2BB").await;
        feed(&server, "3DD", "SJOIN #c 3DD1 o 100").await;
        feed(&server, "2BB", "SJOIN #c 2BB1 o 100").await;
        drained(&mut peer);
        feed(&server, "2BB", "@ts=100 STOPIC #c * bob 9 :theirs").await;
        assert_eq!(drained(&mut peer), [""; 0]);
    }

    /// Two channels that were both in use become one when servers link: our
    /// topic stays if the older one has none. The servers behind us have given
    /// it up by then, so they are told, also if the peer is a TS6 server.
    #[tokio::test]
    async fn a_topic_that_survives_a_netjoin_is_restated() {
        for ts6 in [false, true] {
            let server = test_server();
            let mut far = linked(&server, "3DD").await;
            feed(
                &server,
                "3DD",
                "SJOIN #c 3DD1 o 1748000105\n@ts=1748000105 STOPIC #c 3DD1 eve 9 :ours",
            )
            .await;
            let restated = "@ts=1748000001 STOPIC #c * eve 9 :ours";
            if ts6 {
                let (tx, _rx) = mpsc::channel::<Bytes>(256);
                let link = LinkHandle::new("42X".to_owned(), "irc.x".to_owned(), String::new(), tx);
                server.try_register_link(link.bridged()).unwrap();
                drained(&mut far);
                let lines = [
                    ":42X EUID bob 1 1 +i u h 0 42XAAAAAB * * :r",
                    ":42X SJOIN 1748000001 #c +nt :@42XAAAAAB",
                ];
                apply_ts6(&server, &lines).await.unwrap();
            } else {
                let mut peer = bursting(&server, "2BB");
                drained(&mut far);
                let burst = "UID 2BB 2BB1 0 bob u h * :r\nSJOIN #c 2BB1 o 1748000001\n\
                             SMODE #c * 1748000001 +nt\n@topic-ts PING :2BB";
                feed(&server, "2BB", burst).await;
                let told = drained(&mut peer);
                assert!(told.iter().any(|l| l == restated), "{told:?}");
            }
            let told = drained(&mut far);
            let at = |part: &str| told.iter().position(|l| l.contains(part));
            assert!(at("SJOIN #c") < at(restated), "{ts6}: {told:?}");
            assert!(at(restated).is_some(), "{ts6}: {told:?}");
            assert!(state_of_c(&server).starts_with("1748000001 +nt"));
            assert!(state_of_c(&server).contains("Some(\"ours\")"));
        }
    }

    /// Nobody had set the `+nt` of a dropped channel, so it is still no choice
    /// when the channel comes back.
    #[tokio::test]
    async fn defaults_of_a_channel_that_comes_back_give_way() {
        for (set, left) in [("", "+m"), ("SMODE #c 2BB1 100 +nt", "+mnt")] {
            let server = test_server();
            let _peer = linked(&server, "2BB").await;
            let _far = linked(&server, "3DD").await;
            let lines = format!("SJOIN #c 2BB1 o 100\n{set}\nSPART #c 2BB1 :bye");
            feed(&server, "2BB", &lines).await;
            assert_eq!(state_of_c(&server), "none");
            feed(&server, "2BB", "SJOIN #c 2BB1 - 100").await;
            feed(&server, "3DD", "SJOIN #c 3DD1 - 100\nSMODE #c * 100 +m-nt").await;
            let state = state_of_c(&server);
            assert!(state.starts_with(&format!("100 {left} ")), "{set}: {state}");
        }
    }

    /// The `+nt` nobody has set gives way to what somebody has.
    #[tokio::test]
    async fn defaults_of_an_older_channel_undo_no_setting() {
        for (told, left) in [("+nt *", "+m"), ("+ntl 5 *", "+ml"), ("+nt", "+mnt")] {
            let server = test_server();
            let _peer = linked(&server, "2BB").await;
            let mut far = linked(&server, "3DD").await;
            feed(
                &server,
                "3DD",
                "SJOIN #c 3DD1 o 100\nSMODE #c 3DD1 100 +m-nt",
            )
            .await;
            feed(&server, "2BB", "SJOIN #c 2BB1 - 100").await;
            drained(&mut far);
            feed(&server, "2BB", &format!("SMODE #c * 100 {told}")).await;
            let state = state_of_c(&server);
            assert!(
                state.starts_with(&format!("100 {left} ")),
                "{told}: {state}"
            );
        }
    }

    /// bob lost a nick collision here, and the peer has not heard of it yet.
    /// What bob does there still counts, but bob does not come back.
    #[tokio::test]
    async fn what_a_collided_user_did_elsewhere_still_counts() {
        let server = test_server();
        let mut near = linked(&server, "0ZZ").await;
        let mut peer = linked(&server, "2BB").await;
        feed(&server, "2BB", "SJOIN #c 2BB1 o 100\nSJOIN #c 2BB2 - 100").await;
        feed(&server, "0ZZ", "SJOIN #c 0ZZ1 - 100\nNICK 0ZZ1 bob2BB").await;
        assert!(server.remote_user_by_uid("2BB1").is_none());
        assert_eq!(drained(&mut peer).last().unwrap(), "NICK 0ZZ1 bob2BB");
        drained(&mut near);

        feed(
            &server,
            "2BB",
            "SMODE #c 2BB1 100 +b *!*@x\nSTOPIC #c 2BB1 bob 7 :his\n\
             SKICK #c 2BB1 2BB2 :out\nSJOIN #c 2BB1 o 100",
        )
        .await;
        assert_eq!(
            state_of_c(&server),
            "100 +nt [] [\"*!*@x\"] Some(\"his\") [\"0ZZ1\"]"
        );
        let mut told = drained(&mut near);
        told.retain(|l| !l.starts_with("PING"));
        assert_eq!(
            told,
            [
                "SMODE #c irc.2bb 100 +b *!*@x",
                "@ts=100 STOPIC #c irc.2bb bob 7 :his",
                "SKICK #c irc.2bb 2BB2 :out"
            ]
        );
        // Nobody may speak for a user of another server's.
        let known_as = |uid: &str| server.server_of_unknown_uid("2BB", uid);
        assert_eq!(known_as("2BB1").as_deref(), Some("irc.2bb"));
        for uid in ["2BB", "2B", "", "0ZZ9", "1AA9", "äöü"] {
            assert!(known_as(uid).is_none());
        }
        feed(&server, "2BB", "SMODE #c 0ZZ9 100 +m\nSMODE #c 1AA9 100 +m").await;
        assert!(state_of_c(&server).starts_with("100 +nt "));
    }

    /// A TS6 peer knows no `SMULTI`: the frames are dropped at the bridge,
    /// and a multiline message reaches it as the ordinary lines between
    /// them, as a server older than 1.9.1 gets it.
    #[test]
    fn a_ts6_peer_gets_a_multiline_message_as_single_lines() {
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        assert!(
            server
                .accept_remote_user(crate::state::RemoteUser {
                    server_sid: "42X".to_owned(),
                    uid: "42XAAAAAB".to_owned(),
                    nick: "nina".to_owned(),
                    user: "u".to_owned(),
                    host: "h".to_owned(),
                    account: None,
                    realname: "r".to_owned(),
                    away: None,
                    oper: false,
                    invisible: false,
                    bot: false,
                    only_accounts: false,
                    of_server: false,
                    epoch: String::new(),
                })
                .is_none()
        );
        let source = "nina!u@h".to_owned();
        let line = |msgid: &str, text: &str| LinkMessage::ChanMessage {
            source: source.clone(),
            channel: "#g".to_owned(),
            notice: false,
            msgid: Some(msgid.to_owned()),
            time_ms: Some(1),
            tags: None,
            text: text.to_owned(),
        };
        let frames = [
            LinkMessage::MultilineStart {
                msgid: "B".to_owned(),
                source: source.clone(),
                target: "#g".to_owned(),
                notice: false,
                time_ms: 1,
                tags: None,
            },
            line("B", "one"),
            line("B/1c", "two"),
            LinkMessage::MultilineEnd {
                msgid: "B".to_owned(),
                source: source.clone(),
                target: "#g".to_owned(),
            },
        ];
        let mut mapper = UidMapper::default();
        let out: Vec<Vec<Bytes>> = frames
            .iter()
            .map(|frame| ts6::encode_outbound(frame, &server, &mut mapper, &HashSet::new()))
            .collect();
        assert!(out[0].is_empty() && out[3].is_empty(), "{out:?}");
        let lines: Vec<String> = out[1..3]
            .iter()
            .flatten()
            .map(|l| String::from_utf8_lossy(l).into_owned())
            .collect();
        assert_eq!(
            lines,
            [
                ":42XAAAAAB PRIVMSG #g :one\r\n",
                ":42XAAAAAB PRIVMSG #g :two\r\n"
            ]
        );
    }

    fn uid(sid: &str, uid: &str, nick: &str) -> LinkMessage {
        LinkMessage::Uid {
            sid: sid.to_owned(),
            uid: uid.to_owned(),
            lamport: 1,
            nick: nick.to_owned(),
            user: "u".to_owned(),
            host: "h".to_owned(),
            account: "*".to_owned(),
            realname: "r".to_owned(),
        }
    }

    fn drain(rx: &mut crate::state::MailboxRx) -> String {
        let mut out = String::new();
        while let Ok(msg) = rx.try_recv() {
            if let Outbound::Line(b) = msg {
                out.push_str(&String::from_utf8_lossy(&b));
            }
        }
        out
    }

    /// Drive the real inbound read loop over a duplex stream: an authorized peer's
    /// burst is applied, while frames that spoof our SID or forge a source are
    /// rejected by the origin checks.
    #[tokio::test]
    async fn read_loop_enforces_origin_and_applies_authorized_state() {
        let server = test_server();

        // Local registered client "alice" in #g.
        let (alice, mut alice_rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        {
            let mut d = alice.data.lock();
            d.nick = "alice".to_owned();
            d.user = "alice".to_owned();
            d.host = "h".to_owned();
            d.registered = true;
            d.channels.insert("#g".to_owned());
        }
        server.claim_nick(&server.fold("alice"), &alice);
        let (channel, _) = server.get_or_create_channel("#g", "#g");
        channel.data.lock().members.insert(
            alice.id,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );

        let (mut peer, srv) = tokio::io::duplex(16_384);
        // Authorized peer 2BB: introduce bob, join #g, speak.
        peer.write_all(&uid("2BB", "2BBbob", "bob").to_line())
            .await
            .unwrap();
        peer.write_all(
            &LinkMessage::Sjoin {
                channel: "#g".to_owned(),
                uid: "2BBbob".to_owned(),
                op: false,
                voice: false,
                ts: 0,
            }
            .to_line(),
        )
        .await
        .unwrap();
        peer.write_all(
            &LinkMessage::ChanMessage {
                source: "bob!u@h".to_owned(),
                channel: "#g".to_owned(),
                notice: false,
                msgid: None,
                time_ms: None,
                tags: None,
                text: "hi all".to_owned(),
            }
            .to_line(),
        )
        .await
        .unwrap();
        // Spoof: a UID claiming OUR sid must be rejected.
        peer.write_all(&uid("1AA", "1AAfake", "fake").to_line())
            .await
            .unwrap();
        // Forged source (not a known remote user routed via 2BB) must be dropped.
        peer.write_all(
            &LinkMessage::ChanMessage {
                source: "ghost!x@y".to_owned(),
                channel: "#g".to_owned(),
                notice: false,
                msgid: None,
                time_ms: None,
                tags: None,
                text: "spoofed".to_owned(),
            }
            .to_line(),
        )
        .await
        .unwrap();
        drop(peer); // EOF ends the read loop

        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        read_loop(&mut reader, "2BB", &server, &tokio::sync::Notify::new())
            .await
            .unwrap();

        let seen = drain(&mut alice_rx);
        // Authorized state was applied.
        assert!(
            seen.contains("JOIN") && seen.contains("bob") && seen.contains("hi all"),
            "authorized remote state not applied: {seen:?}"
        );
        // Spoofed/forged frames were rejected.
        assert!(
            !seen.contains("spoofed"),
            "forged-source message was delivered: {seen:?}"
        );
        assert!(
            server.find_remote_user("fake").is_none(),
            "a peer forged a user under our own SID"
        );
    }

    /// A server whose clock is ahead takes away two bans that end. One is over
    /// here, too, and a lasting one has its place by now: only the other is
    /// passed on. For a TS6 server, both of the first have the same mask.
    #[tokio::test]
    async fn the_end_of_a_ban_is_not_passed_on_twice() {
        let server = test_server();
        let (tx, mut onward) = mpsc::channel::<Bytes>(256);
        let link = LinkHandle::new("3DD".into(), "irc.d".into(), "D".into(), tx);
        server.register_link(link);
        let (channel, _) = server.get_or_create_channel("#g", "#g");
        let [over, ending] = [("x!*@*", -1), ("y!*@*", 1)].map(|(mask, secs)| {
            crate::timedban::with_end(now_unix().saturating_add_signed(secs), mask)
        });
        server.server_mode("#g", "+bb", &["x!*@*".to_owned(), ending.clone()]);

        let (mut peer, srv) = tokio::io::duplex(16_384);
        let join = LinkMessage::Sjoin {
            channel: "#g".to_owned(),
            uid: "2BBbob".to_owned(),
            op: true,
            voice: false,
            ts: 0,
        };
        let change = |flags: &str, args: &[&String]| LinkMessage::Smode {
            channel: "#g".to_owned(),
            source: "2BBbob".to_owned(),
            ts: 0,
            flags: flags.to_owned(),
            args: args.iter().map(|&arg| arg.clone()).collect(),
        };
        for frame in [
            uid("2BB", "2BBbob", "bob"),
            join,
            change("-b", &[&over]),
            change("-bb", &[&over, &ending]),
            change("+m", &[]),
        ] {
            peer.write_all(&frame.to_line()).await.unwrap();
        }
        drop(peer);
        while onward.try_recv().is_ok() {}
        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        read_loop(&mut reader, "2BB", &server, &tokio::sync::Notify::new())
            .await
            .unwrap();

        let told: Vec<String> = std::iter::from_fn(|| onward.try_recv().ok())
            .map(|line| String::from_utf8_lossy(&line).trim_end().to_owned())
            .filter(|line| line.starts_with("SMODE "))
            .collect();
        let expected = [change("-b", &[&ending]), change("+m", &[])].map(|frame| {
            String::from_utf8_lossy(&frame.to_line())
                .trim_end()
                .to_owned()
        });
        assert_eq!(told, expected);
        let d = channel.data.lock();
        let bans: Vec<&str> = d.bans.iter().map(|b| b.mask.as_str()).collect();
        assert_eq!(bans, ["x!*@*"]);
        assert!(d.modes.moderated);
    }

    /// The read loop applies the state-sync messages (SJOIN prefix, STOPIC,
    /// SMODE, SAWAY) and forwards authorized frames to OTHER links, so a
    /// multi-hop (tree) topology stays in sync.
    #[tokio::test]
    async fn read_loop_applies_state_sync_and_forwards_to_other_links() {
        let server = test_server();

        // Local registered client "alice" in #g.
        let (alice, mut alice_rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        {
            let mut d = alice.data.lock();
            d.nick = "alice".to_owned();
            d.user = "alice".to_owned();
            d.host = "h".to_owned();
            d.registered = true;
            d.channels.insert("#g".to_owned());
        }
        server.claim_nick(&server.fold("alice"), &alice);
        let (channel, _) = server.get_or_create_channel("#g", "#g");
        channel.data.lock().members.insert(
            alice.id,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );

        // A second, already-established link that should receive forwards.
        let (fwd_tx, mut fwd_rx) = mpsc::channel::<Bytes>(256);
        server.register_link(LinkHandle::new(
            "3DD".to_owned(),
            "irc.d".to_owned(),
            "D".to_owned(),
            fwd_tx,
        ));

        let (mut peer, srv) = tokio::io::duplex(16_384);
        peer.write_all(&uid("2BB", "2BBbob", "bob").to_line())
            .await
            .unwrap();
        peer.write_all(
            &LinkMessage::Sjoin {
                channel: "#g".to_owned(),
                uid: "2BBbob".to_owned(),
                op: true,
                voice: false,
                ts: 0,
            }
            .to_line(),
        )
        .await
        .unwrap();
        peer.write_all(
            &LinkMessage::Stopic {
                ts: 0,
                channel: "#g".to_owned(),
                source: "2BBbob".to_owned(),
                set_by: "bob".to_owned(),
                set_at: 7,
                text: "synced topic".to_owned(),
            }
            .to_line(),
        )
        .await
        .unwrap();
        peer.write_all(
            &LinkMessage::Smode {
                channel: "#g".to_owned(),
                source: "2BBbob".to_owned(),
                ts: 0,
                flags: "+m".to_owned(),
                args: Vec::new(),
            }
            .to_line(),
        )
        .await
        .unwrap();
        peer.write_all(
            &LinkMessage::Saway {
                uid: "2BBbob".to_owned(),
                reason: Some("afk".to_owned()),
            }
            .to_line(),
        )
        .await
        .unwrap();
        drop(peer);

        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        read_loop(&mut reader, "2BB", &server, &tokio::sync::Notify::new())
            .await
            .unwrap();

        // Applied locally.
        let seen = drain(&mut alice_rx);
        assert!(
            seen.contains("TOPIC #g :synced topic") && seen.contains("MODE #g +m"),
            "state sync not announced to local member: {seen:?}"
        );
        {
            let d = channel.data.lock();
            assert!(d.remote_members.get("2BBbob").unwrap().prefix.op);
            assert!(d.modes.moderated);
            assert_eq!(d.topic.as_ref().unwrap().text, "synced topic");
        }
        assert_eq!(
            server.find_remote_user("bob").unwrap().away.as_deref(),
            Some("afk")
        );

        // Forwarded to the other link (multi-hop).
        let mut forwarded = String::new();
        while let Ok(bytes) = fwd_rx.try_recv() {
            forwarded.push_str(&String::from_utf8_lossy(&bytes));
        }
        assert!(
            forwarded.contains("UID 2BB 2BBbob")
                && forwarded.contains("SJOIN #g 2BBbob o")
                && forwarded.contains("STOPIC #g 2BBbob bob 7 :synced topic")
                && forwarded.contains("SMODE #g 2BBbob 0 +m")
                && forwarded.contains("SAWAY 2BBbob :afk"),
            "authorized frames were not forwarded to the other link: {forwarded:?}"
        );
    }

    /// The end of a relayed multiline message waits for room on the links
    /// it goes out on; a local `SQUIT` ends that wait, as it ends the read.
    #[tokio::test]
    async fn a_local_squit_ends_the_wait_for_room_for_a_batch_s_end() {
        let server = test_server();
        // irc.d, with a member of #g, has 98 free slots once bob is known:
        // enough for any single line, not for a message of 120 lines.
        let (d_tx, _d_rx) = mpsc::channel::<Bytes>(200);
        server.register_link(LinkHandle::new(
            "3DD".to_owned(),
            "irc.d".to_owned(),
            "D".to_owned(),
            d_tx.clone(),
        ));
        assert!(server.route_authorize("3DD", "3DD"));
        let _ = server.accept_remote_user(crate::state::RemoteUser {
            server_sid: "3DD".to_owned(),
            uid: "3DDcarol".to_owned(),
            nick: "carol".to_owned(),
            user: "u".to_owned(),
            host: "h".to_owned(),
            account: None,
            realname: "r".to_owned(),
            away: None,
            oper: false,
            invisible: false,
            bot: false,
            only_accounts: false,
            of_server: false,
            epoch: String::new(),
        });
        let _ = server.get_or_create_channel("#g", "#g");
        server.remote_join("#g", "3DDcarol", MemberPrefix::default(), 0);
        for _ in 0..100 {
            d_tx.try_send(Bytes::from_static(b"filler")).expect("room");
        }
        let (mut peer, srv) = tokio::io::duplex(65_536);
        peer.write_all(&uid("2BB", "2BBbob", "bob").to_line())
            .await
            .unwrap();
        let join = LinkMessage::Sjoin {
            channel: "#g".to_owned(),
            uid: "2BBbob".to_owned(),
            op: false,
            voice: false,
            ts: 0,
        };
        peer.write_all(&join.to_line()).await.unwrap();
        let source = "bob!u@h".to_owned();
        let start = LinkMessage::MultilineStart {
            msgid: "B".to_owned(),
            source: source.clone(),
            target: "#g".to_owned(),
            notice: false,
            time_ms: 1,
            tags: None,
        };
        peer.write_all(&start.to_line()).await.unwrap();
        for i in 0..120 {
            let line = LinkMessage::ChanMessage {
                source: source.clone(),
                channel: "#g".to_owned(),
                notice: false,
                msgid: Some(if i == 0 {
                    "B".to_owned()
                } else {
                    format!("B/{i}")
                }),
                time_ms: Some(1),
                tags: None,
                text: "x".to_owned(),
            };
            peer.write_all(&line.to_line()).await.unwrap();
        }
        let end = LinkMessage::MultilineEnd {
            msgid: "B".to_owned(),
            source,
            target: "#g".to_owned(),
        };
        peer.write_all(&end.to_line()).await.unwrap();
        // The peer stays connected: only the SQUIT ends the loop.
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let reading = {
            let (server, shutdown) = (server.clone(), shutdown.clone());
            tokio::spawn(async move {
                let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
                read_loop(&mut reader, "2BB", &server, &shutdown).await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!reading.is_finished(), "the end went out without room");
        shutdown.notify_one();
        tokio::time::timeout(Duration::from_secs(1), reading)
            .await
            .expect("the SQUIT did not end the wait")
            .expect("joins")
            .expect("ends cleanly");
        drop(peer);
    }

    /// A topology introduction that names a server already reachable through
    /// another link is a cycle: the read loop answers ERROR and drops the link.
    #[tokio::test]
    async fn read_loop_refuses_topology_cycles() {
        let server = test_server();
        let (b_tx, mut b_rx) = mpsc::channel::<Bytes>(256);
        server
            .try_register_link(LinkHandle::new(
                "2BB".to_owned(),
                "irc.b".to_owned(),
                "B".to_owned(),
                b_tx,
            ))
            .expect("first link registers");
        let (d_tx, _d_rx) = mpsc::channel::<Bytes>(256);
        server
            .try_register_link(LinkHandle::new(
                "3DD".to_owned(),
                "irc.d".to_owned(),
                "D".to_owned(),
                d_tx,
            ))
            .expect("second link registers");

        let (mut peer, srv) = tokio::io::duplex(16_384);
        // 2BB claims to front 3DD — but 3DD is directly linked to us.
        peer.write_all(
            &LinkMessage::Sserver {
                name: "irc.d2".to_owned(),
                sid: "3DD".to_owned(),
                uplink: "2BB".to_owned(),
                description: "D2".to_owned(),
            }
            .to_line(),
        )
        .await
        .unwrap();
        // The loop must break on the cycle; this frame must never be applied.
        peer.write_all(&uid("2BB", "2BBeve", "eve").to_line())
            .await
            .unwrap();
        drop(peer);

        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        read_loop(&mut reader, "2BB", &server, &tokio::sync::Notify::new())
            .await
            .unwrap();

        let mut sent = String::new();
        while let Ok(bytes) = b_rx.try_recv() {
            sent.push_str(&String::from_utf8_lossy(&bytes));
        }
        assert!(
            sent.contains("ERROR") && sent.contains("cycle"),
            "cycle must be answered with an ERROR: {sent:?}"
        );
        assert!(
            server.find_remote_user("eve").is_none(),
            "frames after a detected cycle must not be applied"
        );
    }

    /// A TS6 `SJOIN` fans out into one native line per member. Forwarded to
    /// a slower link with enough room for an ordinary line but not for the
    /// whole frame, it must wait for room (not overfill the queue and close
    /// that healthy link).
    #[tokio::test]
    async fn a_large_ts6_sjoin_waits_for_room_on_a_slower_link() {
        const MEMBERS: usize = 200;
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        let mut uids = Vec::new();
        for n in 0..MEMBERS {
            let uid = format!("42XA{n:05}");
            assert!(
                server
                    .accept_remote_user(crate::state::RemoteUser {
                        server_sid: "42X".to_owned(),
                        uid: uid.clone(),
                        nick: format!("u{n}"),
                        user: "u".to_owned(),
                        host: "h".to_owned(),
                        account: None,
                        realname: "r".to_owned(),
                        away: None,
                        oper: false,
                        invisible: false,
                        bot: false,
                        only_accounts: false,
                        of_server: false,
                        epoch: String::new(),
                    })
                    .is_none()
            );
            uids.push(uid);
        }
        // irc.c: a queue of 256 with 100 free (room for an ordinary line),
        // drained slowly.
        let (tx, mut slow_rx) = mpsc::channel::<Bytes>(256);
        let slow = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "C".to_owned(), tx);
        let shutdown = slow.shutdown_signal();
        for n in 0..156 {
            slow.send(Bytes::from(format!("OLD{n}\r\n")));
        }
        server.try_register_link(slow).expect("link registers");
        let drainer = tokio::spawn(async move {
            let mut got = Vec::new();
            while let Ok(Some(line)) =
                tokio::time::timeout(std::time::Duration::from_millis(500), slow_rx.recv()).await
            {
                got.push(line);
                if got.len() % 8 == 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                }
            }
            got
        });

        let (mut peer, srv) = tokio::io::duplex(16_384);
        let line = format!(":42X SJOIN 1748000001 #big +nt :{}\r\n", uids.join(" "));
        peer.write_all(line.as_bytes()).await.unwrap();
        drop(peer);
        let ctx = Ts6Ctx {
            mapper: Arc::new(Mutex::new(UidMapper::default())),
            caps: Arc::new(HashSet::new()),
            services: Arc::default(),
        };
        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        ts6_read_loop(
            &mut reader,
            "42X",
            &server,
            &ctx,
            &tokio::sync::Notify::new(),
        )
        .await
        .unwrap();

        let got = drainer.await.unwrap();
        let joins = got
            .iter()
            .filter(|l| String::from_utf8_lossy(l).contains("SJOIN #big"))
            .count();
        assert_eq!(joins, MEMBERS, "every member reaches the slower link");
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), shutdown.notified())
                .await
                .is_err(),
            "the slower but healthy link was closed"
        );
    }

    /// A KICK relayed from another link while an SJOIN block is being
    /// applied waits for the block: the member is visible here from the
    /// moment it joins, but no link gets the KICK ahead of the SJOIN that
    /// adds it. The SJOIN is held right after the join until the KICK, on
    /// another thread, has found the relay step taken and waits for it;
    /// slots alone would not order the two.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_kick_cannot_overtake_the_sjoin_that_adds_its_member() {
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        let uid = "42XA00001".to_owned();
        assert!(
            server
                .accept_remote_user(crate::state::RemoteUser {
                    server_sid: "42X".to_owned(),
                    uid: uid.clone(),
                    nick: "joiner".to_owned(),
                    user: "u".to_owned(),
                    host: "h".to_owned(),
                    account: None,
                    realname: "r".to_owned(),
                    away: None,
                    oper: false,
                    invisible: false,
                    bot: false,
                    only_accounts: false,
                    of_server: false,
                    epoch: String::new(),
                })
                .is_none()
        );
        let (b_tx, _b_rx) = mpsc::channel::<Bytes>(64);
        server.register_link(LinkHandle::new(
            "2BB".to_owned(),
            "irc.b".to_owned(),
            "B".to_owned(),
            b_tx,
        ));
        let (c_tx, mut c_rx) = mpsc::channel::<Bytes>(64);
        server.register_link(LinkHandle::new(
            "3CC".to_owned(),
            "irc.c".to_owned(),
            "C".to_owned(),
            c_tx,
        ));

        let kick = LinkMessage::Skick {
            channel: "#race".to_owned(),
            source: "2BB".to_owned(),
            target: uid.clone(),
            reason: "bye".to_owned(),
        }
        .to_line();
        let (joined_tx, joined_rx) = std::sync::mpsc::channel::<()>();
        let kicker = {
            let server = server.clone();
            std::thread::spawn(move || {
                joined_rx.recv().unwrap();
                relay_skick(&server, "2BB", "#race", "2BB", "42XA00001", "bye", &kick);
            })
        };
        let sjoin = LinkMessage::Sjoin {
            channel: "#race".to_owned(),
            uid: uid.clone(),
            op: false,
            voice: false,
            ts: 1_748_000_001,
        }
        .to_line();
        server
            .forward_reserved("42X", 1, || {
                server.remote_join("#race", &uid, MemberPrefix::default(), 1_748_000_001);
                joined_tx.send(()).unwrap();
                // Hold the block until the KICK waits for it; without the
                // ordering it is relayed now and never waits.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                while server.relay_waits.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "the KICK did not wait for the SJOIN's relay step"
                    );
                    std::thread::yield_now();
                }
                vec![sjoin]
            })
            .await;
        kicker.join().unwrap();

        let mut got = Vec::new();
        while let Ok(line) = c_rx.try_recv() {
            got.push(String::from_utf8_lossy(&line).into_owned());
        }
        let at = |verb: &str| got.iter().position(|l| l.contains(verb));
        let (join_at, kick_at) = (at("SJOIN #race"), at("SKICK #race"));
        assert!(join_at.is_some() && kick_at.is_some(), "{got:?}");
        assert!(join_at < kick_at, "the KICK overtook the SJOIN: {got:?}");
        let gone = server
            .find_channel("#race")
            .is_none_or(|c| !c.data.lock().remote_members.contains_key(&uid));
        assert!(gone, "the kicked member is still in the channel");
    }

    /// While a TS6 `SJOIN` waits for room on a slower link, its members
    /// have not joined here yet: the join and its relay happen together
    /// once every link has room, so a later line about those members (a
    /// `KICK` another link relays meanwhile) cannot reach a link before
    /// the `SJOIN` that adds them.
    #[tokio::test]
    async fn a_ts6_sjoin_joins_only_once_every_link_has_room() {
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        let uids: Vec<String> = (0..3).map(|n| format!("42XA{n:05}")).collect();
        for (n, uid) in uids.iter().enumerate() {
            assert!(
                server
                    .accept_remote_user(crate::state::RemoteUser {
                        server_sid: "42X".to_owned(),
                        uid: uid.clone(),
                        nick: format!("u{n}"),
                        user: "u".to_owned(),
                        host: "h".to_owned(),
                        account: None,
                        realname: "r".to_owned(),
                        away: None,
                        oper: false,
                        invisible: false,
                        bot: false,
                        only_accounts: false,
                        of_server: false,
                        epoch: String::new(),
                    })
                    .is_none()
            );
        }
        // irc.c: a full queue of 8, drained only later.
        let (tx, mut slow_rx) = mpsc::channel::<Bytes>(8);
        let slow = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "C".to_owned(), tx);
        for n in 0..8 {
            slow.send(Bytes::from(format!("OLD{n}\r\n")));
        }
        server.try_register_link(slow).expect("link registers");

        let (mut peer, srv) = tokio::io::duplex(16_384);
        let line = format!(":42X SJOIN 1748000001 #wait +nt :{}\r\n", uids.join(" "));
        peer.write_all(line.as_bytes()).await.unwrap();
        drop(peer);
        let ctx = Ts6Ctx {
            mapper: Arc::new(Mutex::new(UidMapper::default())),
            caps: Arc::new(HashSet::new()),
            services: Arc::default(),
        };
        let mut framed = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        let notify = tokio::sync::Notify::new();
        // Polled by hand: the whole frame is buffered, so a pending poll is
        // the handler waiting for room, with the slower queue still full.
        let mut reader = Box::pin(ts6_read_loop(&mut framed, "42X", &server, &ctx, &notify));
        for _ in 0..2 {
            let pending = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(reader.as_mut().poll(cx).is_pending())
            })
            .await;
            assert!(pending, "the SJOIN did not wait for the full link");
            assert_eq!(slow_rx.len(), 8, "the slower queue was drained");
            assert!(
                server.find_channel("#wait").is_none(),
                "the members joined before their SJOIN could be relayed"
            );
            tokio::time::sleep(crate::state::LINK_ROOM_POLL * 4).await;
        }
        let mut got = Vec::new();
        for _ in 0..8 {
            got.push(slow_rx.recv().await.unwrap());
        }
        reader.await.unwrap();
        let channel = server.find_channel("#wait").expect("the members joined");
        assert_eq!(channel.data.lock().remote_members.len(), 3);
        while let Ok(line) = slow_rx.try_recv() {
            got.push(line);
        }
        let joins = got
            .iter()
            .filter(|l| String::from_utf8_lossy(l).contains("SJOIN #wait"))
            .count();
        assert_eq!(joins, 3, "every member reaches the slower link");
    }

    /// The TS6 read loop translates a solanum-style burst into native state —
    /// topology, users (with accounts), memberships with prefixes, channel
    /// modes, topics, messages — enforces origin, and forwards everything to
    /// other links in the native format.
    #[tokio::test]
    async fn ts6_read_loop_applies_burst_and_forwards_natively() {
        let server = test_server();

        // Local registered client "alice" in #g.
        let (alice, mut alice_rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        {
            let mut d = alice.data.lock();
            d.nick = "alice".to_owned();
            d.user = "alice".to_owned();
            d.host = "h".to_owned();
            d.registered = true;
            d.channels.insert("#g".to_owned());
        }
        server.claim_nick(&server.fold("alice"), &alice);
        let (channel, _) = server.get_or_create_channel("#g", "#g");
        channel.data.lock().members.insert(
            alice.id,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );

        // A ferrix link that should receive native forwards.
        let (fwd_tx, mut fwd_rx) = mpsc::channel::<Bytes>(256);
        server
            .try_register_link(LinkHandle::new(
                "3DD".to_owned(),
                "irc.d".to_owned(),
                "D".to_owned(),
                fwd_tx,
            ))
            .expect("observer link registers");

        let (mut peer, srv) = tokio::io::duplex(16_384);
        for line in [
            // Topology: a leaf behind the TS6 peer.
            ":42X SID irc.leaf 2 5FF :Leaf",
            // Users: EUID with account, plus one on the leaf.
            ":42X EUID bob 1 1748000000 +i ~bob bhost 10.0.0.2 42XAAAAAB bhost bob :Bob",
            ":5FF EUID lea 2 1748000000 +i ~lea lhost 10.0.0.3 5FFAAAAAB lhost * :Lea",
            // Burst join with op prefix and channel modes.
            ":42X SJOIN 1748000001 #g +nt :@42XAAAAAB",
            // Live traffic.
            ":42XAAAAAB PRIVMSG #g :hi from ts6",
            ":42XAAAAAB TMODE 1748000001 #g +v 42XAAAAAB",
            ":42X TB #g 1748000002 bob :bridged topic",
            ":42XAAAAAB AWAY :bbl",
            ":42XAAAAAB ENCAP * LOGIN bobby",
            // Spoof: a UID outside the claimed SID namespace must be dropped.
            ":42X EUID fake 1 1 +i ~f fh 0 1AAAAAAAA fh * :Fake",
        ] {
            peer.write_all(format!("{line}\r\n").as_bytes())
                .await
                .unwrap();
        }
        drop(peer); // EOF ends the read loop

        let ctx = Ts6Ctx {
            mapper: Arc::new(Mutex::new(UidMapper::default())),
            caps: Arc::new(HashSet::new()),
            services: Arc::default(),
        };
        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        ts6_read_loop(
            &mut reader,
            "42X",
            &server,
            &ctx,
            &tokio::sync::Notify::new(),
        )
        .await
        .unwrap();

        // Applied locally: alice saw the join, message, mode, and topic.
        let seen = drain(&mut alice_rx);
        assert!(
            seen.contains("JOIN #g")
                && seen.contains("hi from ts6")
                && seen.contains("MODE #g +v bob")
                && seen.contains("TOPIC #g :bridged topic"),
            "TS6 burst not applied to local member: {seen:?}"
        );
        {
            let d = channel.data.lock();
            assert!(d.remote_members.get("42XAAAAAB").unwrap().prefix.op);
            assert!(d.remote_members.get("42XAAAAAB").unwrap().prefix.voice);
            assert!(d.modes.no_external && d.modes.topic_lock);
        }
        let bob = server.find_remote_user("bob").unwrap();
        assert_eq!(bob.account.as_deref(), Some("bobby"), "ENCAP LOGIN applied");
        assert_eq!(bob.away.as_deref(), Some("bbl"));
        assert!(
            server.find_remote_user("lea").is_some(),
            "leaf user applied"
        );
        assert!(
            server.find_remote_user("fake").is_none(),
            "a UID outside its SID namespace must be rejected"
        );

        // Forwarded to the ferrix link in native format.
        let mut forwarded = String::new();
        while let Ok(bytes) = fwd_rx.try_recv() {
            forwarded.push_str(&String::from_utf8_lossy(&bytes));
        }
        assert!(
            forwarded.contains("SSERVER irc.leaf 5FF 42X")
                && forwarded.contains("UID 42X 42XAAAAAB")
                && forwarded.contains("UID 5FF 5FFAAAAAB")
                && forwarded.contains("SJOIN #g 42XAAAAAB o 1748000001")
                && forwarded.contains("SMODE #g * 1748000001 +nt")
                && forwarded.contains("STOPIC #g * bob 1748000002 :bridged topic")
                && forwarded.contains("SAWAY 42XAAAAAB :bbl")
                && forwarded.contains("SACCOUNT 42XAAAAAB bobby"),
            "TS6 events were not forwarded natively: {forwarded:?}"
        );
    }

    /// The first to join a channel registered here gets no operator status
    /// from a TS6 server either, unless the access list says so.
    #[tokio::test]
    async fn a_ts6_join_to_an_empty_registered_channel_makes_no_operator() {
        let server = test_server();
        assert!(server.register_channel("#mine", "bob"));
        assert!(server.register_channel("#other", "alice"));
        let (tx, mut rx) = mpsc::channel::<Bytes>(256);
        server
            .try_register_link(LinkHandle::new(
                "3DD".to_owned(),
                "irc.d".to_owned(),
                "D".to_owned(),
                tx,
            ))
            .expect("observer link registers");
        let (mut peer, srv) = tokio::io::duplex(16_384);
        for line in [
            ":42X EUID bob 1 1748000000 +i ~bob bhost 10.0.0.2 42XAAAAAB bhost bob :Bob",
            ":42X SJOIN 1748000001 #mine +nt :@42XAAAAAB",
            ":42X SJOIN 1748000001 #other +nt :@42XAAAAAB",
        ] {
            peer.write_all(format!("{line}\r\n").as_bytes())
                .await
                .unwrap();
        }
        drop(peer);
        let ctx = Ts6Ctx {
            mapper: Arc::new(Mutex::new(UidMapper::default())),
            caps: Arc::new(HashSet::new()),
            services: Arc::default(),
        };
        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        let done = tokio::sync::Notify::new();
        ts6_read_loop(&mut reader, "42X", &server, &ctx, &done)
            .await
            .unwrap();

        let op = |name: &str| {
            let channel = server.find_channel(name).unwrap();
            let d = channel.data.lock();
            d.remote_members["42XAAAAAB"].prefix.op
        };
        assert!(op("#mine"));
        assert!(!op("#other"));
        let mut forwarded = String::new();
        while let Ok(bytes) = rx.try_recv() {
            forwarded.push_str(&String::from_utf8_lossy(&bytes));
        }
        let name = &server.info.name;
        assert!(
            forwarded.contains(&format!("SMODE #other {name} 1748000001 -o 42XAAAAAB")),
            "{forwarded}"
        );
        assert!(
            !forwarded.contains(&format!("SMODE #mine {name}")),
            "{forwarded}"
        );
    }

    /// Full TS6 link bring-up against a scripted solanum-style peer: handshake
    /// (PASS/CAPAB/SERVER/SVINFO), then a translated burst — topology-safe
    /// EUIDs with TS6-shaped alias UIDs, SJOINs, and the end-of-burst PING.
    #[tokio::test]
    async fn ts6_handshake_and_burst_round_trip() {
        let server = test_server();

        // One registered local user in a channel so the burst has content.
        let (alice, _alice_rx) = ClientEntry::new(7, "127.0.0.1".to_owned(), 64);
        {
            let mut d = alice.data.lock();
            d.nick = "alice".to_owned();
            d.user = "~alice".to_owned();
            d.host = "h.example".to_owned();
            d.realname = "Alice".to_owned();
            d.registered = true;
            d.channels.insert("#g".to_owned());
        }
        server.claim_nick(&server.fold("alice"), &alice);
        let (channel, _) = server.get_or_create_channel("#g", "#g");
        channel.data.lock().members.insert(
            alice.id,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix {
                    op: true,
                    voice: false,
                },
            },
        );

        let (peer_io, srv_io) = tokio::io::duplex(65_536);
        let task_server = server.clone();
        let task =
            tokio::spawn(
                async move { establish_ts6(srv_io, "linkpw", "irc.sol", &task_server).await },
            );

        let (rd, wr) = tokio::io::split(peer_io);
        let mut rd = FramedRead::new(rd, IrcCodec::new(LINK_MAX_LINE));
        let mut wr = FramedWrite::new(wr, IrcCodec::new(LINK_MAX_LINE));
        for line in [
            "PASS linkpw TS 6 :42X",
            "CAPAB :QS EX IE EUID TB ENCAP",
            "SERVER irc.sol 1 :Solanum",
            "SVINFO 6 6 0 :1750000000",
        ] {
            wr.send(Bytes::from(format!("{line}\r\n"))).await.unwrap();
        }

        // Read our side up to the end-of-burst PING.
        let mut seen = String::new();
        while let Some(frame) = rd.next().await {
            let line = String::from_utf8_lossy(&frame.unwrap()).into_owned();
            let done = line.starts_with(":1AA PING");
            seen.push_str(&line);
            seen.push('\n');
            if done {
                break;
            }
        }
        assert!(
            seen.contains("PASS linkpw TS 6 :1AA"),
            "TS6 PASS not sent: {seen:?}"
        );
        assert!(seen.contains("CAPAB :") && seen.contains("EUID"));
        assert!(seen.contains("SERVER irc.a 1"));
        assert!(seen.contains("SVINFO 6 6 0"));
        // alice bursts as an EUID under a TS6-shaped alias in our namespace.
        assert!(
            seen.contains("EUID alice 2") && seen.contains(" 1AAAAAAAA "),
            "burst EUID missing or alias not TS6-shaped: {seen:?}"
        );
        assert!(
            seen.contains("SJOIN") && seen.contains("#g") && seen.contains("@1AAAAAAAA"),
            "burst SJOIN missing member with op prefix: {seen:?}"
        );
        assert!(server.has_links(), "link is registered during the session");

        // Peer disconnects: the bridge tears the link down cleanly.
        drop(rd);
        drop(wr);
        task.await.unwrap().unwrap();
        assert!(!server.has_links(), "link is dropped on disconnect");
    }

    /// A registered local user `nick` with client id `id`.
    fn ts6_local(server: &Arc<Server>, id: u64, nick: &str) -> Arc<ClientEntry> {
        let (entry, rx) = ClientEntry::new(id, "127.0.0.1".to_owned(), 256);
        std::mem::forget(rx); // keep the mailbox open
        {
            let mut d = entry.data.lock();
            d.nick = nick.to_owned();
            d.user = "~abcdefghij".to_owned();
            d.host = "::1".to_owned();
            d.registered = true;
            d.oper = true;
        }
        assert!(server.claim_nick(&server.fold(nick), &entry));
        entry
    }

    /// What a TS6 peer with `caps` gets for `lines` (after the burst).
    fn ts6_encoded(server: &Server, caps: &[&str], lines: &[LinkMessage]) -> Vec<String> {
        let caps: HashSet<String> = caps.iter().map(|c| (*c).to_owned()).collect();
        let mut mapper = UidMapper::default();
        lines
            .iter()
            .flat_map(|msg| ts6::encode_outbound(msg, server, &mut mapper, &caps))
            .map(|l| String::from_utf8_lossy(&l).trim_end().to_owned())
            .collect()
    }

    /// The frames solanum refuses, ignores or drops the link over are sent
    /// in the form it takes.
    #[tokio::test]
    async fn frames_for_a_ts6_peer_are_ones_solanum_accepts() {
        let server = test_server();
        let _alice = ts6_local(&server, 1, "alice");
        let (channel, _) = server.get_or_create_channel("#g", "#g");
        channel.data.lock().created_at = 5;
        let solanum = ["EUID", "ENCAP", "TB", "EOPMOD", "EX", "IE", "CHW"];
        let uid = "1AA1".to_owned();

        // Umodes are the user's; user and host are cut to what it accepts;
        // an empty real name (it drops the link) becomes the nick.
        let alice = LinkMessage::Uid {
            sid: "1AA".to_owned(),
            uid: uid.clone(),
            lamport: 0,
            nick: "alice".to_owned(),
            user: "~abcdefghij".to_owned(),
            host: "::1".to_owned(),
            account: "*".to_owned(),
            realname: String::new(),
        };
        let intro = ts6_encoded(&server, &solanum, std::slice::from_ref(&alice));
        let fields: Vec<&str> = intro[0].split(' ').collect();
        assert_eq!(
            fields[5..],
            [
                "+o",
                "~abcdefghi",
                "0::1",
                "0",
                "1AAAAAAAA",
                "0::1",
                "*",
                ":alice"
            ],
            "{intro:?}"
        );
        assert_eq!(intro[1..], [":1AAAAAAAA ENCAP * OPER ferrixd"]);

        // (a native message, what goes out)
        let topic = |source: &str| LinkMessage::Stopic {
            ts: 5,
            channel: "#g".to_owned(),
            source: source.to_owned(),
            set_by: "bob".to_owned(),
            set_at: 7,
            text: "hi".to_owned(),
        };
        let mode = |source: &str, flags: &str, args: &[&str]| LinkMessage::Smode {
            channel: "#g".to_owned(),
            source: source.to_owned(),
            ts: 5,
            flags: flags.to_owned(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
        };
        let wallops = |source: &str| LinkMessage::Swallops {
            source: source.to_owned(),
            text: "hey".to_owned(),
        };
        for (msg, expected) in [
            (topic("*"), ":1AA ETB 5 #g 7 bob :hi"),
            (topic("irc.a"), ":1AA ETB 5 #g 7 bob :hi"),
            (topic("1AA1"), ":1AAAAAAAA TOPIC #g :hi"),
            // A live change overwrites, a restated one merges.
            (mode("1AA1", "+k", &["key"]), ":1AAAAAAAA TMODE 5 #g +k key"),
            (mode("*", "+k", &["key"]), ":1AA SJOIN 5 #g +k key :"),
            (mode("irc.a", "-k", &[]), ":1AA TMODE 5 #g -k *"),
            (
                mode("1AA1", "+b", &["~a:eve"]),
                ":1AAAAAAAA TMODE 5 #g +b $a:eve",
            ),
            (mode("1AA1", "+q", &[]), ""),
            (wallops("alice!~abcdefghij@::1"), ":1AAAAAAAA WALLOPS :hey"),
            (wallops("irc.a"), ":1AA WALLOPS :hey"),
            (
                LinkMessage::Saccount {
                    uid: uid.clone(),
                    account: "acc".to_owned(),
                },
                ":1AAAAAAAA ENCAP * LOGIN acc",
            ),
            (
                LinkMessage::Schghost {
                    user: None,
                    uid: uid.clone(),
                    host: "new.host".to_owned(),
                },
                ":1AA CHGHOST 1AAAAAAAA new.host",
            ),
            (
                LinkMessage::Sumode {
                    uid: uid.clone(),
                    flags: "+oB".to_owned(),
                },
                ":1AAAAAAAA MODE 1AAAAAAAA :+o\n:1AAAAAAAA ENCAP * OPER ferrixd",
            ),
            (
                LinkMessage::Sknock {
                    source: uid.clone(),
                    channel: "#g".to_owned(),
                    mask: "m".to_owned(),
                },
                "",
            ),
            (
                LinkMessage::Sjoin {
                    channel: "+modeless".to_owned(),
                    uid: uid.clone(),
                    op: false,
                    voice: false,
                    ts: 5,
                },
                "",
            ),
        ] {
            let sent = ts6_encoded(&server, &solanum, std::slice::from_ref(&msg));
            let want: Vec<&str> = expected.lines().collect();
            assert_eq!(sent, want, "{msg:?}");
        }
        // Logging out needs no services server: the user signs on again.
        let logout = ts6_encoded(
            &server,
            &solanum,
            &[
                alice,
                LinkMessage::Saccount {
                    uid,
                    account: "*".to_owned(),
                },
            ],
        );
        assert!(
            logout
                .last()
                .unwrap()
                .starts_with(":1AAAAAAAA SIGNON alice ~abcdefghi 0::1 ")
                && logout.last().unwrap().ends_with(" 0"),
            "{logout:?}"
        );
        // A server's topic, for a peer without ETB.
        assert_eq!(
            ts6_encoded(&server, &["EUID", "TB"], &[topic("irc.a"), topic("*")]),
            [":1AA TOPIC #g bob 7 :hi", ":1AA TB #g 7 bob :hi"]
        );
    }

    /// Lines from a TS6 peer as solanum writes them, after which the state
    /// here is the peer's.
    #[tokio::test]
    async fn solanum_s_frames_are_applied() {
        let server = test_server();
        let (tx, mut to_ferrix) = mpsc::channel::<Bytes>(256);
        server
            .try_register_link(LinkHandle::new(
                "3DD".to_owned(),
                "irc.d".to_owned(),
                "D".to_owned(),
                tx,
            ))
            .unwrap();
        let (tx, _to_solanum) = mpsc::channel::<Bytes>(256);
        server
            .try_register_link(
                LinkHandle::new("42X".to_owned(), "irc.sol".to_owned(), "S".to_owned(), tx)
                    .bridged(),
            )
            .unwrap();
        let mut lines: Vec<&str> = vec![
            ":42X EUID bob 1 5 +Zio ~bob h 0 42XAAAAAB h * :Bob",
            ":42X EUID eve 1 5 + ~eve h 0 42XAAAAAC h eve :Eve",
            // No `n`: the channel is new here, but not `+nt` for that.
            ":42X SJOIN 9 #new +tzlk 5 key :@42XAAAAAB 42XAAAAAC",
            ":42X BMASK 9 #new b :*!*@bad $a:troll $j:#x",
            ":42X BMASK 9 #new q :*!*@quiet",
            ":42X TB #new 10 bob!~bob@h :first",
            // Unknown modes with arguments do not shift the known ones.
            ":42XAAAAAB TMODE 9 #new +qjv-k *!*@mute 5:2 42XAAAAAC *",
            // From a server: applied, not merged.
            ":42X TMODE 9 #new +l 3",
            ":42X SJOIN 9 #left +nt :42XAAAAAC",
            ":42XAAAAAC JOIN 0",
            ":42XAAAAAB AWAY :gone",
            ":42XAAAAAB AWAY :",
            ":42XAAAAAB MODE 42XAAAAAB :-o",
            ":42XAAAAAC SIGNON eva ~eva h2 6 0",
        ];
        let seen = apply_ts6(&server, &lines).await;
        assert!(seen.is_ok());
        let channel = server.find_channel("#new").unwrap();
        // eve left with JOIN 0; bob is still there.
        {
            let d = channel.data.lock();
            assert_eq!(d.created_at, 9);
            assert!(!d.modes.no_external && d.modes.topic_lock);
            assert_eq!(d.modes.key, None);
            assert_eq!(d.modes.limit, Some(3));
            let bans: Vec<_> = d.bans.iter().map(|b| b.mask.clone()).collect();
            assert_eq!(bans, ["*!*@bad", "~a:troll", "~m:*!*@quiet", "~m:*!*@mute"]);
            assert_eq!(d.topic.as_ref().unwrap().text, "first");
            assert_eq!(d.remote_members.len(), 1);
        }
        assert!(server.find_channel("#left").is_none());
        let bob = server.find_remote_user("bob").unwrap();
        assert!(bob.invisible && !bob.oper && bob.away.is_none());
        let eve = server.find_remote_user("eva").unwrap();
        assert_eq!(eve.hostmask(), "eva!~eva@h2");
        assert_eq!(eve.account, None);

        // All of it went on to the ferrix link, in frames it knows.
        let mut forwarded = Vec::new();
        while let Ok(line) = to_ferrix.try_recv() {
            forwarded.push(String::from_utf8_lossy(&line).trim_end().to_owned());
        }
        for expected in [
            "SUMODE 42XAAAAAB +io",
            "SMODE #new * 9 +tlk-n 5 key",
            "SMODE #new * 9 +bb *!*@bad ~a:troll",
            "SMODE #new * 9 +b ~m:*!*@quiet",
            "SMODE #new 42XAAAAAB 9 +bv-k ~m:*!*@mute 42XAAAAAC",
            "SMODE #new irc.sol 9 +l 3",
            "SCHGHOST 42XAAAAAC h2 ~eva",
            "SACCOUNT 42XAAAAAC *",
        ] {
            assert!(
                forwarded.iter().any(|l| l.replace(" :", " ") == expected),
                "{expected:?} not in {forwarded:#?}"
            );
        }
        // An unauthorised server cannot set lists.
        lines = vec![":9ZZ BMASK 9 #new b :*!*@forged"];
        apply_ts6(&server, &lines).await.unwrap();
        assert_eq!(channel.data.lock().bans.len(), 4);
    }

    /// A TS6 server knows no ends. It gets the mask alone, can lift it, and
    /// does not make it last for ever by naming it in a burst.
    #[tokio::test]
    async fn a_ban_with_an_end_is_a_ban_for_a_ts6_peer() {
        let server = test_server();
        let (tx, mut to_ferrix) = mpsc::channel::<Bytes>(256);
        server
            .try_register_link(LinkHandle::new(
                "3DD".to_owned(),
                "irc.d".to_owned(),
                "D".to_owned(),
                tx,
            ))
            .unwrap();
        assert!(server.route_authorize("42X", "42X"));
        let lines = [
            ":42X EUID bob 1 5 +i ~bob h 0 42XAAAAAB h * :Bob",
            ":42X SJOIN 9 #new +nt :@42XAAAAAB",
        ];
        apply_ts6(&server, &lines).await.unwrap();
        let end = crate::state::now_unix() + 600;
        let ban = crate::timedban::with_end(end, "*!*@bad");
        let mute = crate::timedban::with_end(end, "~m:*!*@quiet");
        let args = [ban.clone(), mute.clone()];
        server.server_mode("#new", "+bb", &args);
        let mode = |source: &str, flags: &str| LinkMessage::Smode {
            channel: "#new".to_owned(),
            source: source.to_owned(),
            ts: 9,
            flags: flags.to_owned(),
            args: args.to_vec(),
        };
        assert_eq!(
            ts6_encoded(&server, &[], &[mode("irc.a", "+bb"), mode("irc.a", "-bb")]),
            [
                ":1AA TMODE 9 #new +bq *!*@bad *!*@quiet",
                ":1AA TMODE 9 #new -bq *!*@bad *!*@quiet"
            ]
        );
        let bans = || -> Vec<String> {
            let channel = server.find_channel("#new").unwrap();
            let d = channel.data.lock();
            d.bans.iter().map(|b| b.mask.clone()).collect()
        };
        let mut told = || {
            let mut out = Vec::new();
            while let Ok(line) = to_ferrix.try_recv() {
                let line = String::from_utf8_lossy(&line).trim_end().replace(" :", " ");
                out.extend(line.strip_prefix("SMODE #new ").map(str::to_owned));
            }
            out
        };
        told();
        // It is bursting what it had from us, and more.
        let lines = [
            ":42X BMASK 9 #new b :*!*@BAD *!*@more",
            ":42X BMASK 9 #new q :*!*@quiet",
        ];
        apply_ts6(&server, &lines).await.unwrap();
        assert_eq!(bans(), [ban.as_str(), &mute, "*!*@more"]);
        assert_eq!(told(), ["* 9 +b *!*@more"]);
        // Lifted there, and set again without an end.
        apply_ts6(
            &server,
            &[":42XAAAAAB TMODE 9 #new -b+bo-q *!*@bad *!*@bad 42XAAAAAB *!*@quiet"],
        )
        .await
        .unwrap();
        assert_eq!(bans(), ["*!*@more", "*!*@bad"]);
        assert_eq!(
            told(),
            [format!(
                "42XAAAAAB 9 -b+bo-b {ban} *!*@bad 42XAAAAAB {mute}"
            )]
        );
    }

    /// `&` channels are ours alone: a TS6 peer's frames about one that has
    /// the same name here change nothing.
    #[tokio::test]
    async fn ts6_frames_about_a_local_channel_are_dropped() {
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        let (channel, _) = server.get_or_create_channel("&here", "&here");
        let alice = ts6_local(&server, 1, "alice");
        channel.data.lock().members.insert(
            alice.id,
            crate::state::Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );
        let lines = [
            ":42X EUID bob 1 5 +i ~bob h 0 42XAAAAAB h * :Bob",
            ":42X SJOIN 1 &here +m :@42XAAAAAB",
            ":42XAAAAAB JOIN 1 &here +",
            ":42X BMASK 0 &here b :*!*@bad",
            ":42X TMODE 0 &here +s",
            ":42X TOPIC &here bob 10 :theirs",
            ":42X TB &here 10 bob :theirs",
            ":42X ETB 0 &here 10 bob :theirs",
            ":42X KICK &here 1AA1 :out",
        ];
        apply_ts6(&server, &lines).await.unwrap();
        assert!(server.find_remote_user("bob").is_some());
        let d = channel.data.lock();
        assert!(d.bans.is_empty() && d.topic.is_none() && d.remote_members.is_empty());
        assert_eq!(d.modes.render(true).0, "+nt");
        assert_eq!(d.members.len(), 1);
    }

    /// Everything a new channel sends to a link fits the room held for it,
    /// also on a TS6 link, which is told the modes of every new channel.
    #[tokio::test]
    async fn a_ts6_sjoin_that_creates_a_channel_stays_within_its_room() {
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        let (tx, mut rx) = mpsc::channel::<Bytes>(256);
        let other = LinkHandle::new("43X".to_owned(), "irc.t".to_owned(), "T".to_owned(), tx);
        server.try_register_link(other.bridged()).unwrap();
        let lines = [
            ":42X EUID bob 1 5 +i ~bob h 0 42XAAAAAB h * :Bob",
            ":42X SJOIN 9 #new +nt :@42XAAAAAB",
        ];
        apply_ts6(&server, &lines).await.unwrap();
        let mut sent = Vec::new();
        while let Ok(line) = rx.try_recv() {
            sent.push(String::from_utf8_lossy(&line).trim_end().to_owned());
        }
        let about: Vec<_> = sent.iter().filter(|l| l.contains("#new")).collect();
        // One member and the modes: the two lines that were reserved.
        assert_eq!(about.len(), 2, "{sent:#?}");
    }

    /// A solanum user recreating a channel registered here: the `+nt` solanum
    /// gives every new channel does not undo the saved `-nt`.
    #[tokio::test]
    async fn a_ts6_sjoin_does_not_undo_a_registration_s_modes() {
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        let (channel, _) = server.get_or_create_channel("#reg", "#reg");
        {
            let mut d = channel.data.lock();
            d.modes.no_external = false;
            d.modes.topic_lock = false;
            d.modes.secret = true;
        }
        assert!(server.register_channel("#reg", "alice"));
        server.reap_channel("#reg");
        let lines = [
            ":42X EUID bob 1 5 +i ~bob h 0 42XAAAAAB h * :Bob",
            ":42X SJOIN 9 #reg +nt :@42XAAAAAB",
        ];
        apply_ts6(&server, &lines).await.unwrap();
        let channel = server.find_channel("#reg").unwrap();
        assert_eq!(channel.data.lock().modes.render(true).0, "+s");
    }

    /// A user in more channels than a link has room for leaves them all at
    /// once: the link gets every line and stays up.
    #[tokio::test]
    async fn leaving_many_channels_waits_for_room_on_a_slower_link() {
        const CHANNELS: usize = 100;
        for leave in ["JOIN 0", "PART"] {
            let server = test_server();
            assert!(server.route_authorize("42X", "42X"));
            apply_ts6(
                &server,
                &[":42X EUID bob 1 5 +i ~bob h 0 42XAAAAAB h * :Bob"],
            )
            .await
            .unwrap();
            let names: Vec<String> = (0..CHANNELS).map(|n| format!("#{n}")).collect();
            for name in &names {
                server.remote_join(name, "42XAAAAAB", MemberPrefix::default(), 9);
            }
            // Room for the 64 lines any frame may take, but no more.
            let (tx, mut rx) = mpsc::channel::<Bytes>(LINK_ROOM_LINES);
            let slow = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "C".to_owned(), tx);
            server.try_register_link(slow).unwrap();
            let drainer = tokio::spawn(async move {
                let mut got = 0;
                let wait = Duration::from_millis(300);
                while let Ok(Some(_)) = tokio::time::timeout(wait, rx.recv()).await {
                    got += 1;
                }
                got
            });
            let line = match leave {
                "PART" => format!(":42XAAAAAB PART {}", names.join(",")),
                _ => format!(":42XAAAAAB {leave}"),
            };
            apply_ts6(&server, &[&line]).await.unwrap();
            assert!(server.channels_of_remote("42XAAAAAB").is_empty());
            assert_eq!(drainer.await.unwrap(), CHANNELS, "{leave}");
        }
    }

    /// The writer encodes later than the server changes: a `SIGNON` has the
    /// identity as of its place in the queue, not a nick taken since.
    #[tokio::test]
    async fn a_queued_user_name_change_does_not_run_ahead() {
        let server = test_server();
        let alice = ts6_local(&server, 1, "alice");
        let uid = "1AA1".to_owned();
        let intro = LinkMessage::Uid {
            sid: "1AA".to_owned(),
            uid: uid.clone(),
            lamport: 0,
            nick: "alice".to_owned(),
            user: "a".to_owned(),
            host: "h".to_owned(),
            account: "acc".to_owned(),
            realname: "A".to_owned(),
        };
        let change = LinkMessage::Schghost {
            uid: uid.clone(),
            host: "h2".to_owned(),
            user: Some("b".to_owned()),
        };
        let nick = LinkMessage::Nick {
            uid: uid.clone(),
            nick: "bob".to_owned(),
        };
        let logout = LinkMessage::Saccount {
            uid,
            account: "*".to_owned(),
        };
        // By the time the queue is written she is bob already.
        alice.data.lock().nick = "bob".to_owned();
        let got = ts6_encoded(
            &server,
            &["EUID"],
            &[intro, change.clone(), nick, logout, change],
        );
        let signons: Vec<Vec<&str>> = got
            .iter()
            .filter(|l| l.contains(" SIGNON "))
            .map(|l| {
                let w: Vec<&str> = l.split(' ').collect();
                vec![w[2], w[3], w[4], w[6].trim_start_matches(':')]
            })
            .collect();
        assert_eq!(
            signons,
            [
                ["alice", "b", "h2", "acc"],
                ["bob", "b", "h2", "0"],
                ["bob", "b", "h2", "0"]
            ],
            "{got:?}"
        );
    }

    /// A user name changed by a `SIGNON` shows in the user's channels, and
    /// reaches a TS6 network behind another link.
    #[tokio::test]
    async fn a_changed_user_name_is_taken_over_everywhere() {
        let server = test_server();
        assert!(server.route_authorize("42X", "42X"));
        let lines = [
            ":42X EUID bob 1 5 +i ~bob h 0 42XAAAAAB h bob :Bob",
            ":42X SJOIN 9 #new +nt :@42XAAAAAB",
            ":42XAAAAAB SIGNON bob robert h2 6 bob",
        ];
        apply_ts6(&server, &lines).await.unwrap();
        let channel = server.find_channel("#new").unwrap();
        let mask = channel.data.lock().remote_members["42XAAAAAB"].hostmask();
        assert_eq!(mask, "bob!robert@h2");

        let uid = "42XAAAAAB".to_owned();
        let change = |user: Option<&str>| LinkMessage::Schghost {
            uid: uid.clone(),
            host: "h2".to_owned(),
            user: user.map(str::to_owned),
        };
        let intro = LinkMessage::Uid {
            sid: "42X".to_owned(),
            uid: uid.clone(),
            lamport: 5,
            nick: "bob".to_owned(),
            user: "~bob".to_owned(),
            host: "h".to_owned(),
            account: "bob".to_owned(),
            realname: "Bob".to_owned(),
        };
        let got = ts6_encoded(
            &server,
            &["EUID", "ENCAP"],
            &[intro, change(Some("robert")), change(None)],
        );
        let words: Vec<&str> = got[got.len() - 2].split(' ').collect();
        assert_eq!(words[1..5], ["SIGNON", "bob", "robert", "h2"], "{got:?}");
        assert_eq!(words[6].trim_start_matches(':'), "bob", "{got:?}");
        assert!(got.last().unwrap().contains(" CHGHOST "), "{got:?}");
    }

    /// Run the TS6 read loop of link `42X` over `lines`, to the end.
    async fn apply_ts6(server: &Arc<Server>, lines: &[&str]) -> Result<()> {
        let (mut peer, srv) = tokio::io::duplex(65_536);
        for line in lines {
            peer.write_all(format!("{line}\r\n").as_bytes()).await?;
        }
        drop(peer);
        let ctx = Ts6Ctx {
            mapper: Arc::new(Mutex::new(UidMapper::default())),
            caps: Arc::new(HashSet::new()),
            services: Arc::default(),
        };
        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        ts6_read_loop(
            &mut reader,
            "42X",
            server,
            &ctx,
            &tokio::sync::Notify::new(),
        )
        .await
    }

    /// `read_loop` on a registered link whose peer says nothing by itself.
    /// `answer`: whether it answers a `PING`.
    async fn quiet_link(answer: bool, wait: Duration) -> Option<Result<()>> {
        let server = test_server();
        let (tx, mut rx) = mpsc::channel::<Bytes>(64);
        let handle = LinkHandle::new("2BB".to_owned(), "irc.b".to_owned(), "B".to_owned(), tx);
        server.try_register_link(handle).unwrap();
        let (mut peer, srv) = tokio::io::duplex(4096);
        let mut reader = FramedRead::new(srv, IrcCodec::new(LINK_MAX_LINE));
        let peer = async move {
            while let Some(line) = rx.recv().await {
                if answer && line.starts_with(b"PING") {
                    peer.write_all(b"PONG :irc.a\r\n").await.unwrap();
                }
            }
        };
        let shutdown = tokio::sync::Notify::new();
        tokio::select! {
            result = read_loop(&mut reader, "2BB", &server, &shutdown) => Some(result),
            () = peer => None,
            () = tokio::time::sleep(wait) => None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_peer_is_given_up() {
        let limit = LINK_PING_AFTER + LINK_PING_TIMEOUT + LINK_PING_AFTER / 3;
        let end = quiet_link(false, limit)
            .await
            .expect("the link still stands");
        let err = end.unwrap_err().to_string();
        assert!(err.contains("ping timeout"), "{err}");
        assert!(
            quiet_link(true, limit * 10).await.is_none(),
            "a quiet peer that answers was given up"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn every_step_of_dialling_is_bounded() {
        // Accepts the connection (the kernel does) and stays silent. By name,
        // which may stand for an address nobody listens on as well.
        let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let pem = crate::tls::generate_self_signed_pem(&["localhost".to_owned()]).unwrap();
        let (cert, key) = (dir.path().join("c.pem"), dir.path().join("k.pem"));
        std::fs::write(&cert, &pem.cert_pem).unwrap();
        std::fs::write(&key, &pem.key_pem).unwrap();
        let tls = crate::config::TlsConfig {
            cert: Some(cert),
            key: Some(key),
            self_signed_dev: false,
            dev_hostnames: Vec::new(),
            reload_interval_secs: 0,
            acme: None,
            hsts_max_age_secs: None,
            post_quantum: Default::default(),
        };
        let peer = LinkConfig {
            name: "irc.b".to_owned(),
            connect: Some(
                format!("localhost:{}", silent.local_addr().unwrap().port())
                    .try_into()
                    .unwrap(),
            ),
            password: "pw".to_owned(),
            ..Default::default()
        };
        let config = crate::tls::build_link_client_config(&tls).unwrap();
        let err = connect_now(peer, test_server(), config).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("TLS handshake timed out"),
            "{err:#}"
        );

        let (_peer, srv) = tokio::io::duplex(4096);
        let err = establish(srv, "pw", "irc.b", &test_server())
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("server handshake timed out"),
            "{err}"
        );
    }
}
