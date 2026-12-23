//! Listener layer: accept, TLS-terminate, and spawn a task per client.
//!
//! Sockets are bound by the caller and handed in already-bound, so binding
//! failures surface at startup and tests can listen on an ephemeral port.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use tokio::net::{TcpListener, TcpStream};
use tracing::{Instrument, debug, info, info_span, warn};

use crate::connection::{self, ConnContext};
use crate::tls::SharedServerTls;

/// Bind every address of a listener. `key` names it in errors.
///
/// # Errors
///
/// An address cannot be bound; the error names it.
pub fn bind_all(key: &str, addrs: &[SocketAddr]) -> Result<Vec<TcpListener>> {
    addrs
        .iter()
        .map(|&addr| {
            bind(addr, shares_port(addr, addrs)).with_context(|| format!("binding {key} to {addr}"))
        })
        .collect()
}

/// Whether the IPv6 wildcard `addr` must leave its port on IPv4 to another
/// of `addrs`: elsewhere it takes IPv4 clients as well.
fn shares_port(addr: SocketAddr, addrs: &[SocketAddr]) -> bool {
    addr.is_ipv6()
        && addrs
            .iter()
            .any(|other| other.is_ipv4() && other.port() == addr.port())
}

fn bind(addr: SocketAddr, only_v6: bool) -> std::io::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    if only_v6 {
        socket.set_only_v6(true)?;
    }
    // As the standard library does: a restart may bind at once. (On Windows
    // the option means something else.)
    #[cfg(unix)]
    socket.set_reuse_address(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    TcpListener::from_std(socket.into())
}

/// The client behind a new connection: `peer`, or whom a proxy names (see
/// [`crate::proxy`]). `None`: a proxy did not say it properly.
async fn client_of(
    stream: &mut TcpStream,
    peer: SocketAddr,
    params: &ConnContext,
) -> Option<SocketAddr> {
    match params.server.proxies.accept(stream, peer).await {
        Ok(client) => Some(client),
        Err(err) => {
            debug!(%peer, %err, "connection from a proxy refused");
            None
        }
    }
}

/// The client of a WebSocket connection: `peer`, or whom a trusted reverse
/// proxy names in the `headers` of the upgrade request.
fn websocket_client(
    peer: SocketAddr,
    headers: &crate::websocket::Headers,
    params: &ConnContext,
) -> SocketAddr {
    let headers = headers.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    params.server.proxies.client(peer, headers)
}

/// How long a listener pauses after a failed `accept`. The usual cause is
/// descriptor exhaustion (`EMFILE`), and the listening socket then stays
/// readable: retrying at once spins a core and writes a warning per spin
/// until the disk is full, while the pause lets connections close.
pub(crate) const ACCEPT_ERROR_PAUSE: Duration = Duration::from_millis(50);

/// Log a failed `accept` and pause before the next one.
pub(crate) async fn accept_failed(addr: SocketAddr, err: &std::io::Error) {
    warn!(%addr, %err, "accept failed");
    tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
}

/// Accept TLS connections forever, terminating TLS before handing off. The
/// acceptor is rebuilt per connection from `tls`, so a `REHASH`-triggered
/// certificate swap takes effect for new handshakes without a restart.
pub async fn run_tls(
    listener: TcpListener,
    tls: Arc<SharedServerTls>,
    params: ConnContext,
    handshake_timeout: Duration,
) -> Result<()> {
    let addr = listener
        .local_addr()
        .context("reading TLS listener local address")?;
    info!(%addr, "TLS listener accepting");

    loop {
        let (mut stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                // Transient accept errors (e.g. fd exhaustion) must not kill the
                // listener.
                accept_failed(addr, &err).await;
                continue;
            }
        };
        prepare(&stream, peer);

        let acceptor = tls.acceptor();
        let params = params.clone();
        tokio::spawn(async move {
            let Some(peer) = client_of(&mut stream, peer, &params).await else {
                return;
            };
            // A stalled TLS handshake must not pin a task/fd: bound it in time
            // (connection throttling / handshake CPU protection).
            let tls = match tokio::time::timeout(handshake_timeout, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => tls,
                Ok(Err(err)) => {
                    debug!(%peer, %err, "TLS handshake failed");
                    return;
                }
                Err(_elapsed) => {
                    debug!(%peer, "TLS handshake timed out");
                    return;
                }
            };
            // Extract the client certificate fingerprint for SASL EXTERNAL.
            let cert_fp = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(<[_]>::first)
                .map(crate::tls::cert_fingerprint);
            let kx = crate::tls::kx_group(tls.get_ref().1);
            connection::serve(tls, peer, params, cert_fp, true, kx)
                .instrument(info_span!("conn", %peer))
                .await;
        });
    }
}

/// Accept plaintext connections forever. Intended for local testing only; the
/// configuration layer refuses a non-loopback plaintext bind by default.
pub async fn run_plain(listener: TcpListener, params: ConnContext) -> Result<()> {
    let addr = listener
        .local_addr()
        .context("reading plaintext listener local address")?;
    warn!(%addr, "PLAINTEXT listener accepting — traffic on this port is unencrypted");

    loop {
        let (mut stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                accept_failed(addr, &err).await;
                continue;
            }
        };
        prepare(&stream, peer);

        let params = params.clone();
        tokio::spawn(async move {
            let Some(peer) = client_of(&mut stream, peer, &params).await else {
                return;
            };
            connection::serve(stream, peer, params, None, false, None)
                .instrument(info_span!("conn", %peer))
                .await;
        });
    }
}

/// Accept plaintext WebSocket (`ws://`) connections forever. Loopback-only by
/// default (the config layer refuses a non-loopback plaintext bind); put a TLS
/// terminating proxy in front, or use [`run_wss`], for anything public.
pub async fn run_ws(
    listener: TcpListener,
    params: ConnContext,
    handshake_timeout: Duration,
) -> Result<()> {
    let addr = listener
        .local_addr()
        .context("reading WebSocket listener local address")?;
    warn!(%addr, "PLAINTEXT WebSocket listener accepting — traffic on this port is unencrypted");

    loop {
        let (mut stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                accept_failed(addr, &err).await;
                continue;
            }
        };
        prepare(&stream, peer);

        let params = params.clone();
        tokio::spawn(async move {
            let Some(peer) = client_of(&mut stream, peer, &params).await else {
                return;
            };
            // A stalled upgrade handshake must not pin a task/fd.
            let max_line = params.max_line;
            let (ws, headers) = match tokio::time::timeout(
                handshake_timeout,
                crate::websocket::accept_request(stream, max_line),
            )
            .await
            {
                Ok(Ok(ws)) => ws,
                Ok(Err(err)) => {
                    debug!(%peer, %err, "WebSocket handshake failed");
                    return;
                }
                Err(_elapsed) => {
                    debug!(%peer, "WebSocket handshake timed out");
                    return;
                }
            };
            let peer = websocket_client(peer, &headers, &params);
            connection::serve(ws, peer, params, None, false, None)
                .instrument(info_span!("conn", %peer))
                .await;
        });
    }
}

/// Accept secure WebSocket (`wss://`) connections forever: terminate TLS, then
/// perform the WebSocket handshake, then hand the byte stream to the connection
/// layer (marked secure, with any client-certificate fingerprint for SASL
/// EXTERNAL).
pub async fn run_wss(
    listener: TcpListener,
    tls: Arc<SharedServerTls>,
    params: ConnContext,
    handshake_timeout: Duration,
) -> Result<()> {
    let addr = listener
        .local_addr()
        .context("reading secure WebSocket listener local address")?;
    info!(%addr, "TLS WebSocket listener accepting");

    loop {
        let (mut stream, peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(err) => {
                accept_failed(addr, &err).await;
                continue;
            }
        };
        prepare(&stream, peer);

        let acceptor = tls.acceptor();
        let params = params.clone();
        tokio::spawn(async move {
            let Some(peer) = client_of(&mut stream, peer, &params).await else {
                return;
            };
            let tls = match tokio::time::timeout(handshake_timeout, acceptor.accept(stream)).await {
                Ok(Ok(tls)) => tls,
                Ok(Err(err)) => {
                    debug!(%peer, %err, "TLS handshake failed");
                    return;
                }
                Err(_elapsed) => {
                    debug!(%peer, "TLS handshake timed out");
                    return;
                }
            };
            let cert_fp = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(<[_]>::first)
                .map(crate::tls::cert_fingerprint);
            let kx = crate::tls::kx_group(tls.get_ref().1);
            let max_line = params.max_line;
            let (ws, headers) = match tokio::time::timeout(
                handshake_timeout,
                crate::websocket::accept_request(tls, max_line),
            )
            .await
            {
                Ok(Ok(ws)) => ws,
                Ok(Err(err)) => {
                    debug!(%peer, %err, "WebSocket handshake failed");
                    return;
                }
                Err(_elapsed) => {
                    debug!(%peer, "WebSocket handshake timed out");
                    return;
                }
            };
            let peer = websocket_client(peer, &headers, &params);
            connection::serve(ws, peer, params, cert_fp, true, kx)
                .instrument(info_span!("conn", %peer))
                .await;
        });
    }
}

/// Common per-socket setup and logging.
fn prepare(stream: &TcpStream, peer: SocketAddr) {
    // Disable Nagle: IRC is latency-sensitive and messages are small.
    if let Err(err) = stream.set_nodelay(true) {
        debug!(%peer, %err, "set_nodelay failed");
    }
    debug!(event = "connection.accepted", %peer, "accepted connection");
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn each_address_is_bound_and_a_taken_one_is_named() {
        let any: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let bound = bind_all("server.tls_bind", &[any, any]).unwrap();
        assert_eq!(bound.len(), 2);
        let taken = bound[1].local_addr().unwrap();
        let err = bind_all("server.wss_bind", &[any, taken]).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("binding server.wss_bind to {taken}")
        );
    }

    #[test]
    fn ipv6_leaves_a_shared_port_to_ipv4() {
        let addrs: Vec<SocketAddr> = ["0.0.0.0:6697", "[::]:6697", "[::]:7000"]
            .iter()
            .map(|a| a.parse().unwrap())
            .collect();
        let shared: Vec<bool> = addrs.iter().map(|&a| shares_port(a, &addrs)).collect();
        assert_eq!(shared, [false, true, false]);
    }
}
