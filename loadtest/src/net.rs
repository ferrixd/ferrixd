//! Connecting a load client: plaintext or TLS, from a chosen loopback source
//! address, with the time each step took.
//!
//! The TLS client accepts any server certificate (load runs target a
//! self-signed dev listener) but still verifies the handshake signature with
//! the ring provider's algorithms, so the CPU cost of a handshake is the
//! cost a real client imposes on the server.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpSocket;
use tokio_rustls::TlsConnector;

/// The reading side of a load connection.
pub type Reader = BufReader<Box<dyn AsyncRead + Unpin + Send>>;
/// The writing side of a load connection.
pub type Writer = Box<dyn AsyncWrite + Unpin + Send>;

/// How long a protocol write may take where the caller sets no deadline.
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a connection may take, TLS handshake included.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);

/// How long a cut-off write's shutdown may take (TLS sends close_notify,
/// which a peer that does not read can hold up).
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// [`send_by`] with a deadline [`SEND_TIMEOUT`] from now.
pub async fn send(writer: &mut Writer, bytes: &[u8]) -> io::Result<()> {
    send_by(writer, bytes, tokio::time::Instant::now() + SEND_TIMEOUT).await
}

/// Write `bytes` and flush them by `deadline` (a TLS stream can keep
/// encrypted bytes buffered after `write_all` returns, until the next write
/// or a flush). A write cut off may leave a partial line, so the connection
/// is then shut down (within [`SHUTDOWN_GRACE`]) and the writer replaced by
/// one that always fails: nothing can follow the fragment. The error is
/// `TimedOut`.
pub async fn send_by(
    writer: &mut Writer,
    bytes: &[u8],
    deadline: tokio::time::Instant,
) -> io::Result<()> {
    let write = async {
        writer.write_all(bytes).await?;
        writer.flush().await
    };
    if let Ok(result) = tokio::time::timeout_at(deadline, write).await {
        return result;
    }
    let _ = tokio::time::timeout(SHUTDOWN_GRACE, writer.shutdown()).await;
    *writer = Box::new(Severed);
    Err(io::ErrorKind::TimedOut.into())
}

/// The writing side of a connection a cut-off write left unusable.
struct Severed;

impl AsyncWrite for Severed {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, _: &[u8]) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// How long the steps of one connection took.
#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    /// TCP connect (SYN → established).
    pub tcp: Duration,
    /// TLS handshake after the TCP connect; zero in plaintext.
    pub tls: Duration,
}

/// Opens connections, in plaintext or TLS.
#[derive(Clone)]
pub struct Dialer {
    tls: Option<TlsConnector>,
}

impl std::fmt::Debug for Dialer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dialer")
            .field("tls", &self.tls.is_some())
            .finish()
    }
}

impl Dialer {
    pub fn new(tls: bool) -> Self {
        if !tls {
            return Self { tls: None };
        }
        // The classic ring provider: the generator offers X25519 (and the
        // NIST curves), not the hybrid post-quantum groups the daemon
        // prefers, so a handshake here is the cost of a classic client.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .unwrap_or_else(|e| {
                eprintln!("TLS configuration: {e}");
                std::process::exit(64)
            })
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AnyCert(provider)))
            .with_no_client_auth();
        Self {
            tls: Some(TlsConnector::from(Arc::new(config))),
        }
    }

    /// Connect to `addr` from `127.0.0.<src>`, within [`CONNECT_TIMEOUT`].
    pub async fn connect(
        &self,
        addr: SocketAddr,
        src: Ipv4Addr,
    ) -> io::Result<(Reader, Writer, Timing)> {
        self.connect_within(addr, src, CONNECT_TIMEOUT).await
    }

    /// Neither a TCP connect nor a TLS handshake ends by itself when the
    /// peer accepts the connection and then says nothing.
    async fn connect_within(
        &self,
        addr: SocketAddr,
        src: Ipv4Addr,
        limit: Duration,
    ) -> io::Result<(Reader, Writer, Timing)> {
        tokio::time::timeout(limit, self.open(addr, src))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "connect timed out"))?
    }

    async fn open(&self, addr: SocketAddr, src: Ipv4Addr) -> io::Result<(Reader, Writer, Timing)> {
        let started = Instant::now();
        let socket = TcpSocket::new_v4()?;
        // A loopback source cannot reach another host: there the system
        // picks the address.
        if addr.ip().is_loopback() {
            socket.bind(SocketAddr::new(IpAddr::V4(src), 0))?;
        }
        let stream = socket.connect(addr).await?;
        stream.set_nodelay(true).ok();
        let tcp = started.elapsed();
        let Some(connector) = &self.tls else {
            let (rd, wr) = stream.into_split();
            return Ok((
                BufReader::new(Box::new(rd) as Box<dyn AsyncRead + Unpin + Send>),
                Box::new(wr),
                Timing {
                    tcp,
                    tls: Duration::ZERO,
                },
            ));
        };
        let name = ServerName::try_from("localhost").map_err(io::Error::other)?;
        let tls_started = Instant::now();
        let stream = connector.connect(name, stream).await?;
        let tls = tls_started.elapsed();
        let (rd, wr) = tokio::io::split(stream);
        Ok((
            BufReader::new(Box::new(rd) as Box<dyn AsyncRead + Unpin + Send>),
            Box::new(wr),
            Timing { tcp, tls },
        ))
    }
}

/// The source address for client `id` spread over `src_ips` loopback
/// addresses (used only when the target is a loopback address).
pub fn source(id: usize, src_ips: usize) -> Ipv4Addr {
    Ipv4Addr::new(127, 0, 0, (1 + (id % src_ips.max(1))) as u8)
}

/// Accepts any certificate; verifies handshake signatures for real.
#[derive(Debug)]
struct AnyCert(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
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
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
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

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_silent_tls_peer_does_not_hold_up_the_connect() {
        // The listener's backlog completes the TCP connect; nothing answers
        // the handshake.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dialer = Dialer::new(true);
        let connect = dialer.connect_within(addr, source(0, 1), Duration::from_millis(200));
        let result = tokio::time::timeout(Duration::from_secs(10), connect)
            .await
            .unwrap();
        assert_eq!(result.err().unwrap().kind(), io::ErrorKind::TimedOut);
    }
}
