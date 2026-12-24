//! A small, strict HTTP/1.1 server for ferrixd's own endpoints (file
//! uploads, the web client, the admin API).
//!
//! Deliberately minimal: one request per connection (`Connection: close`),
//! bodies only with `Content-Length` (no chunked uploads), bounded header
//! size, per-route body limits checked *before* the body is read, timeouts
//! on every phase, and `Expect: 100-continue` support for `curl`-style
//! uploaders. TLS reuses the IRC listeners' hot-reloadable certificate.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::Result;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpListener;
use tracing::debug;

use crate::tls::SharedServerTls;

/// Longest accepted request head (request line + headers).
const MAX_HEAD: usize = 16 * 1024;
/// Time allowed for the TLS handshake and the request head.
const HEAD_TIMEOUT: Duration = Duration::from_secs(15);
/// Time allowed for the request body.
const BODY_TIMEOUT: Duration = Duration::from_secs(300);
/// Time allowed for writing the response, or for one piece of a stream.
const WRITE_TIMEOUT: Duration = Duration::from_secs(300);
const PIECE_TIMEOUT: Duration = Duration::from_secs(60);
/// Bytes of a stream held at once.
const PIECE: usize = 64 * 1024;
/// Smallest answer worth compressing.
const MIN_COMPRESSED: usize = 1024;

/// A parsed request.
#[derive(Debug, Clone)]
pub struct Request {
    /// Upper-case method.
    pub method: String,
    /// Path without the query string (not percent-decoded).
    pub path: String,
    /// Raw query string (without `?`).
    pub query: String,
    /// Headers, names lower-cased.
    pub headers: Vec<(String, String)>,
    /// The body (empty without `Content-Length`).
    pub body: Vec<u8>,
    /// The peer.
    pub peer: SocketAddr,
    /// Whether the connection was TLS.
    pub secure: bool,
    /// The TLS key exchange group, when TLS.
    pub kx: Option<String>,
    /// Who [`Service::authorize_body`] authenticated, if anyone.
    pub principal: Option<String>,
    /// The raw bytes read so far (head and any body), for upgrades.
    raw: Vec<u8>,
}

impl Request {
    /// The first header named `name` (lower-case).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// A query parameter (not percent-decoded).
    #[must_use]
    pub fn query_param(&self, name: &str) -> Option<&str> {
        self.query
            .split('&')
            .filter_map(|p| p.split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v)
    }

    /// Whether the client takes the content coding `coding`.
    #[must_use]
    pub fn accepts_encoding(&self, coding: &str) -> bool {
        let refused = |params: &str| {
            params
                .split(';')
                .filter_map(|p| p.trim().split_once('='))
                .any(|(k, q)| k.trim() == "q" && q.trim().parse::<f32>().is_ok_and(|q| q <= 0.0))
        };
        self.headers
            .iter()
            .filter(|(k, _)| k == "accept-encoding")
            .flat_map(|(_, v)| v.split(','))
            .map(|item| item.split_once(';').unwrap_or((item, "")))
            .any(|(name, params)| name.trim().eq_ignore_ascii_case(coding) && !refused(params))
    }

    /// Whether the client already has the version `etag` (`If-None-Match`).
    #[must_use]
    pub fn has_version(&self, etag: &str) -> bool {
        self.header("if-none-match").is_some_and(|list| {
            list.split(',')
                .map(|tag| tag.trim().trim_start_matches("W/"))
                .any(|tag| tag == "*" || tag == etag)
        })
    }

    /// The part of a resource of `len` bytes in the version `etag` that is
    /// asked for. Several ranges, or a malformed one, mean all of it.
    #[must_use]
    pub fn byte_range(&self, len: u64, etag: &str) -> ByteRange {
        let Some(spec) = self
            .header("range")
            .filter(|_| self.method == "GET")
            .filter(|_| self.header("if-range").is_none_or(|tag| tag == etag))
            .and_then(|r| r.strip_prefix("bytes="))
        else {
            return ByteRange::Full;
        };
        let number = |s: &str| s.bytes().all(|b| b.is_ascii_digit()).then(|| s.parse());
        let (start, end) = match spec.trim().split_once('-') {
            // The last bytes.
            Some(("", last)) => match number(last) {
                Some(Ok(last)) => (
                    if last == 0 {
                        len
                    } else {
                        len.saturating_sub(last)
                    },
                    len,
                ),
                _ => return ByteRange::Full,
            },
            Some((first, "")) => match number(first) {
                Some(Ok(first)) => (first, len),
                _ => return ByteRange::Full,
            },
            Some((first, last)) => match (number(first), number(last)) {
                (Some(Ok::<u64, _>(first)), Some(Ok::<u64, _>(last))) if first <= last => {
                    (first, last.saturating_add(1).min(len))
                }
                _ => return ByteRange::Full,
            },
            None => return ByteRange::Full,
        };
        if start >= len {
            return ByteRange::Unsatisfiable;
        }
        ByteRange::Part {
            start,
            len: end - start,
        }
    }

    /// A cookie value.
    #[must_use]
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k == "cookie")
            .flat_map(|(_, v)| v.split(';'))
            .filter_map(|c| c.trim().split_once('='))
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v)
    }
}

/// A body read while it is sent, so that a large file is never in memory as
/// a whole.
pub struct Streamed {
    /// Its length, announced to the client.
    pub len: u64,
    /// Where it comes from. If it ends early, so does the connection, and
    /// the client notices.
    pub source: Box<dyn AsyncRead + Send + Sync + Unpin>,
}

impl std::fmt::Debug for Streamed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Streamed")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// What part of a resource a request asks for (`Range`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ByteRange {
    /// All of it.
    Full,
    /// `len` bytes from `start`.
    Part {
        /// First byte.
        start: u64,
        /// How many.
        len: u64,
    },
    /// A part it does not have (`416`).
    Unsatisfiable,
}

/// A response.
#[derive(Debug)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Headers.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
    /// The body instead, if it is sent from its source.
    pub stream: Option<Streamed>,
}

impl Response {
    /// The body `source`, `len` bytes long.
    #[must_use]
    pub fn streamed(
        status: u16,
        content_type: &str,
        len: u64,
        source: Box<dyn AsyncRead + Send + Sync + Unpin>,
    ) -> Self {
        Self {
            stream: Some(Streamed { len, source }),
            ..Self::new(status, content_type, Vec::new())
        }
    }

    /// Add `value` to a list header such as `Vary`.
    #[must_use]
    pub fn and(self, name: &str, value: &str) -> Self {
        let list = self
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| format!("{v}, {value}"));
        self.with(name, list.as_deref().unwrap_or(value))
    }

    /// Compress a JSON answer the client takes compressed.
    fn compressed(self, gzip: bool) -> Self {
        use std::io::Write as _;
        let json = self
            .headers
            .iter()
            .any(|(k, v)| k == "Content-Type" && v == "application/json");
        // (A file of the web client can be compressed already.)
        let done = self
            .headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("Content-Encoding"));
        if !json || done || self.body.len() < MIN_COMPRESSED {
            return self;
        }
        let plain = self.and("Vary", "Accept-Encoding");
        if !gzip {
            return plain;
        }
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        match encoder
            .write_all(&plain.body)
            .and_then(|()| encoder.finish())
        {
            Ok(body) => Self { body, ..plain }.with("Content-Encoding", "gzip"),
            Err(_) => plain,
        }
    }

    /// A response with a body and content type.
    #[must_use]
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".to_owned(), content_type.to_owned())],
            body: body.into(),
            stream: None,
        }
    }

    /// A plain-text response.
    #[must_use]
    pub fn text(status: u16, text: &str) -> Self {
        Self::new(status, "text/plain; charset=utf-8", format!("{text}\n"))
    }

    /// A JSON response.
    #[must_use]
    pub fn json(status: u16, value: &serde_json::Value) -> Self {
        Self::new(status, "application/json", value.to_string())
    }

    /// An empty response.
    #[must_use]
    pub fn empty(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
            stream: None,
        }
    }

    /// Set a header, replacing one of the same name.
    #[must_use]
    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    fn head_bytes(&self, head_only: bool) -> Vec<u8> {
        let mut head = format!("HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        for (name, value) in &self.headers {
            // Headers are built by us, but never let a value split the head.
            if !name.contains(['\r', '\n', ':']) && !value.contains(['\r', '\n']) {
                head.push_str(&format!("{name}: {value}\r\n"));
            }
        }
        let length = self
            .stream
            .as_ref()
            .map_or(self.body.len() as u64, |s| s.len);
        // Without a body by definition; the length would be that of a 200.
        let bodiless = matches!(self.status, 100..200 | 204 | 304);
        if !bodiless && (!head_only || length > 0) {
            head.push_str(&format!("Content-Length: {length}\r\n"));
        }
        head.push_str("Connection: close\r\n\r\n");
        head.into_bytes()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        411 => "Length Required",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// A boxed response future.
pub type BoxFuture = Pin<Box<dyn Future<Output = Response> + Send>>;

/// A byte stream a connection can be handed over as.
pub trait IoStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> IoStream for T {}

/// A connection taken over by [`Service::upgrade`]: the bytes already read
/// (the request head) are replayed before the rest of the stream, so a
/// protocol handler can parse the request itself.
pub struct Upgraded {
    prefix: Vec<u8>,
    pos: usize,
    inner: Box<dyn IoStream>,
}

impl std::fmt::Debug for Upgraded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upgraded")
            .field("prefix", &self.prefix.len())
            .finish_non_exhaustive()
    }
}

impl AsyncRead for Upgraded {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        if self.pos < self.prefix.len() {
            let n = buf.remaining().min(self.prefix.len() - self.pos);
            let start = self.pos;
            buf.put_slice(&self.prefix[start..start + n]);
            self.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Upgraded {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// An HTTP application.
pub trait Service: Send + Sync + 'static {
    /// The largest body accepted for `method path` (0 = none), checked
    /// before the body is read.
    fn body_limit(&self, method: &str, path: &str) -> usize;
    /// Decide, from the request head alone, whether its body may be read:
    /// `Ok(principal)` (who authenticated, if the route needs it) or the
    /// response to send instead. Runs before `100 Continue` and before any
    /// body byte is buffered, so a route that needs credentials never
    /// buffers a body for an unauthenticated peer.
    fn authorize_body(&self, _request: &Request) -> Result<Option<String>, Response> {
        Ok(None)
    }
    /// Handle one request.
    fn handle(self: Arc<Self>, request: Request) -> BoxFuture;
    /// Whether this request switches protocols (e.g. a WebSocket upgrade)
    /// and should be handed to [`Service::upgrade`] instead.
    fn wants_upgrade(&self, _request: &Request) -> bool {
        false
    }
    /// Open connections one source network may hold. A service whose
    /// connections are long-lived sessions (WebSocket IRC) raises it with
    /// its own per-source session limit, so one reverse proxy carrying many
    /// users is not cut off below that limit.
    fn max_connections_per_source(&self) -> usize {
        MAX_CONNECTIONS_PER_SOURCE
    }
    /// The proxies whose word about a client's address counts.
    fn proxies(&self) -> crate::proxy::Proxies {
        crate::proxy::Proxies::default()
    }
    /// The `Strict-Transport-Security` duration to send over TLS, if any.
    fn hsts_max_age(&self) -> Option<u64> {
        None
    }
    /// Take over the connection; the request head is replayed first.
    fn upgrade(
        self: Arc<Self>,
        _request: Request,
        _stream: Upgraded,
    ) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        Box::pin(async {})
    }
}

/// Accept connections on `listener` forever, over TLS when `tls` is given.
///
/// # Errors
///
/// Never returns normally; errors on individual connections are logged.
pub async fn serve<S: Service>(
    listener: TcpListener,
    tls: Option<Arc<SharedServerTls>>,
    service: Arc<S>,
) -> Result<()> {
    let slots = Arc::new(Slots::default());
    let proxies = service.proxies();
    loop {
        let (mut stream, peer) = match listener.accept().await {
            Ok((stream, peer)) => (stream, crate::connection::canonical_peer(peer)),
            Err(err) => {
                debug!(%err, "http accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        // A proxy carries many clients: each is counted once it is known.
        let per_source = if proxies.is_proxy(peer.ip()) {
            MAX_CONNECTIONS
        } else {
            service.max_connections_per_source()
        };
        let Some(slot) = ConnectionSlot::take(&slots, peer, per_source) else {
            debug!(%peer, "http connection refused: too many open connections");
            continue;
        };
        let _ = stream.set_nodelay(true);
        let service = service.clone();
        let tls = tls.clone();
        let proxies = proxies.clone();
        tokio::spawn(async move {
            let slot = slot;
            let peer = match proxies.accept(&mut stream, peer).await {
                Ok(client) => client,
                Err(err) => {
                    debug!(%peer, %err, "http connection from a proxy refused");
                    return;
                }
            };
            match tls {
                Some(tls) => {
                    let acceptor = tls.acceptor();
                    match tokio::time::timeout(HEAD_TIMEOUT, acceptor.accept(stream)).await {
                        Ok(Ok(stream)) => {
                            let kx = crate::tls::kx_group(stream.get_ref().1);
                            connection_kx(stream, peer, true, kx, service, Some(slot)).await;
                        }
                        _ => debug!(%peer, "http TLS handshake failed"),
                    }
                }
                None => connection_kx(stream, peer, false, None, service, Some(slot)).await,
            }
        });
    }
}

/// Open connections one source network may hold by default (see
/// [`Service::max_connections_per_source`]).
pub const MAX_CONNECTIONS_PER_SOURCE: usize = 64;
/// Open connections the listener holds in total.
const MAX_CONNECTIONS: usize = 8192;

/// Open-connection counts of one listener.
#[derive(Debug, Default)]
struct Slots {
    total: std::sync::atomic::AtomicUsize,
    per_source: dashmap::DashMap<std::net::IpAddr, usize>,
}

/// One accepted connection's place in [`Slots`], released on drop.
#[derive(Debug)]
struct ConnectionSlot {
    slots: Arc<Slots>,
    source: std::net::IpAddr,
    /// Whether it counts towards [`MAX_CONNECTIONS`].
    total: bool,
}

impl ConnectionSlot {
    fn take(slots: &Arc<Slots>, peer: SocketAddr, per_source: usize) -> Option<Self> {
        use std::sync::atomic::Ordering;
        let source = crate::authlimit::source_key(peer.ip());
        {
            let mut count = slots.per_source.entry(source).or_insert(0);
            if *count >= per_source {
                return None;
            }
            if slots.total.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                slots.total.fetch_sub(1, Ordering::AcqRel);
                drop(count);
                slots.per_source.remove_if(&source, |_, &n| n == 0);
                return None;
            }
            *count += 1;
        }
        Some(Self {
            slots: slots.clone(),
            source,
            total: true,
        })
    }

    /// Whether `client` is not whom this slot counts.
    fn is_other(&self, client: SocketAddr) -> bool {
        crate::authlimit::source_key(client.ip()) != self.source
    }

    /// The place of the `client` a proxy speaks for on this connection.
    fn for_client(&self, client: SocketAddr, per_source: usize) -> Option<Self> {
        let source = crate::authlimit::source_key(client.ip());
        let mut count = self.slots.per_source.entry(source).or_insert(0);
        if *count >= per_source {
            return None;
        }
        *count += 1;
        Some(Self {
            slots: self.slots.clone(),
            source,
            total: false,
        })
    }
}

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        if self.total {
            self.slots
                .total
                .fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
        }
        if let Some(mut count) = self.slots.per_source.get_mut(&self.source) {
            *count = count.saturating_sub(1);
        }
        self.slots
            .per_source
            .remove_if(&self.source, |_, &n| n == 0);
    }
}

/// Serve one request on an established stream (also the test entry point).
pub async fn connection<St, S>(stream: St, peer: SocketAddr, secure: bool, service: Arc<S>)
where
    St: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Service,
{
    connection_kx(stream, peer, secure, None, service, None).await;
}

/// [`connection`], recording the TLS key exchange group.
async fn connection_kx<St, S>(
    mut stream: St,
    peer: SocketAddr,
    secure: bool,
    kx: Option<String>,
    service: Arc<S>,
    slot: Option<ConnectionSlot>,
) where
    St: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    S: Service,
{
    let mut head_only = false;
    // Held until the connection ends, for the client a proxy named too.
    let mut client_slot = None;
    let mut admit = |client: SocketAddr| {
        let Some(slot) = slot.as_ref().filter(|s| s.is_other(client)) else {
            return true;
        };
        client_slot = slot.for_client(client, service.max_connections_per_source());
        client_slot.is_some()
    };
    let response = match read_request(&mut stream, peer, secure, kx, &*service, &mut admit).await {
        Ok(mut request) if service.wants_upgrade(&request) => {
            let upgraded = Upgraded {
                prefix: std::mem::take(&mut request.raw),
                pos: 0,
                inner: Box::new(stream),
            };
            service.upgrade(request, upgraded).await;
            return;
        }
        Ok(request) => {
            head_only = request.method == "HEAD";
            let gzip = request.accepts_encoding("gzip");
            service.clone().handle(request).await.compressed(gzip)
        }
        Err(Some(response)) => response,
        Err(None) => return,
    };
    let mut response = match service.hsts_max_age().filter(|_| secure) {
        Some(secs) => response.with("Strict-Transport-Security", &format!("max-age={secs}")),
        None => response,
    };
    // (Its length stays, for the head: `HEAD` asks for just that.)
    let body = response.stream.take();
    if let Some(body) = &body {
        response.stream = Some(Streamed {
            len: body.len,
            source: Box::new(tokio::io::empty()),
        });
    }
    let body = body.filter(|_| !head_only);
    let sent = tokio::time::timeout(WRITE_TIMEOUT, async {
        stream.write_all(&response.head_bytes(head_only)).await?;
        if !head_only {
            stream.write_all(&response.body).await?;
        }
        stream.flush().await
    })
    .await;
    if !matches!(sent, Ok(Ok(()))) {
        return;
    }
    if let Some(body) = body
        && let Err(err) = send_stream(&mut stream, body).await
    {
        // Not closed properly on purpose: the client must see that a part is
        // missing.
        debug!(%peer, %err, "http response cut short");
        return;
    }
    let _ = tokio::time::timeout(PIECE_TIMEOUT, stream.shutdown()).await;
}

/// Send exactly `body.len` bytes of its source.
async fn send_stream<St>(stream: &mut St, body: Streamed) -> std::io::Result<()>
where
    St: AsyncWrite + Unpin,
{
    let mut source = body.source;
    let mut left = body.len;
    let mut piece = vec![0u8; PIECE];
    while left > 0 {
        let want = usize::try_from(left).map_or(PIECE, |left| left.min(PIECE));
        let n = source.read(&mut piece[..want]).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        left -= n as u64;
        tokio::time::timeout(PIECE_TIMEOUT, stream.write_all(&piece[..n]))
            .await
            .map_err(|_| std::io::Error::from(std::io::ErrorKind::TimedOut))??;
    }
    stream.flush().await
}

/// Read and parse one request. `Err(Some)` is an error response to send,
/// `Err(None)` means drop the connection.
async fn read_request<St, S>(
    stream: &mut St,
    peer: SocketAddr,
    secure: bool,
    kx: Option<String>,
    service: &S,
    admit: &mut (dyn FnMut(SocketAddr) -> bool + Send),
) -> Result<Request, Option<Response>>
where
    St: AsyncRead + AsyncWrite + Unpin,
    S: Service,
{
    let mut buf = Vec::with_capacity(2048);
    let head_end = tokio::time::timeout(HEAD_TIMEOUT, async {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(pos) = memchr::memmem::find(&buf, b"\r\n\r\n") {
                return Ok(pos);
            }
            if buf.len() > MAX_HEAD {
                return Err(Some(Response::text(431, "request head too large")));
            }
            let n = stream.read(&mut chunk).await.map_err(|_| None)?;
            if n == 0 {
                return Err(None);
            }
            buf.extend_from_slice(&chunk[..n]);
        }
    })
    .await
    .map_err(|_| None)??;

    let head = std::str::from_utf8(&buf[..head_end])
        .map_err(|_| Some(Response::text(400, "bad request")))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split(' ');
    let (Some(method), Some(target), Some(version)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err(Some(Response::text(400, "bad request line")));
    };
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return Err(Some(Response::text(400, "bad request line")));
    }
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            return Err(Some(Response::text(400, "bad header")));
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_owned(), q.to_owned()),
        None => (target.to_owned(), String::new()),
    };
    let method = method.to_ascii_uppercase();
    let named = headers.iter().map(|(k, v)| (k.as_str(), v.as_str()));
    let peer = service.proxies().client(peer, named);
    if !admit(peer) {
        debug!(%peer, "http request refused: too many open connections");
        return Err(Some(Response::text(429, "too many open connections")));
    }
    let mut request = Request {
        method,
        path,
        query,
        headers,
        body: Vec::new(),
        peer,
        secure,
        kx,
        principal: None,
        raw: Vec::new(),
    };

    if request
        .header("transfer-encoding")
        .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
    {
        return Err(Some(Response::text(
            411,
            "chunked bodies are not supported; send Content-Length",
        )));
    }
    let length = match request.header("content-length") {
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| Some(Response::text(400, "bad Content-Length")))?,
        None => 0,
    };
    if length > 0 {
        let limit = service.body_limit(&request.method, &request.path);
        if length > limit {
            return Err(Some(Response::text(413, "body too large")));
        }
        request.principal = service.authorize_body(&request).map_err(Some)?;
        if request
            .header("expect")
            .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
        {
            stream
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .map_err(|_| None)?;
        }
        let mut body = buf[head_end + 4..].to_vec();
        if body.len() > length {
            body.truncate(length);
        }
        let need = length - body.len();
        if need > 0 {
            // Grow with the bytes that actually arrive: a declared length is
            // not an allocation a peer can make us do up front.
            tokio::time::timeout(
                BODY_TIMEOUT,
                (&mut *stream).take(need as u64).read_to_end(&mut body),
            )
            .await
            .map_err(|_| None)?
            .map_err(|_| None)?;
            if body.len() != length {
                return Err(None);
            }
        }
        request.body = body;
    } else {
        request.raw = buf;
    }
    Ok(request)
}

/// The content type for a file extension.
#[must_use]
pub fn content_type(path: &str) -> &'static str {
    let ext = path
        .rsplit_once('.')
        .map_or("", |(_, e)| e)
        .to_ascii_lowercase();
    match ext.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "webmanifest" => "application/manifest+json",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "webp" => "image/webp",
        "woff2" => "font/woff2",
        "txt" => "text/plain; charset=utf-8",
        "wasm" => "application/wasm",
        _ => "application/octet-stream",
    }
}

/// The compressed variant of `path` in `coding` made when the client was
/// built (`app.js.br`), unless the file was changed since.
async fn variant(path: &std::path::Path, extension: &str) -> Option<Vec<u8>> {
    let mut name = path.as_os_str().to_owned();
    name.push(extension);
    let name = std::path::PathBuf::from(name);
    let modified = |m: std::fs::Metadata| m.modified().ok();
    let made = modified(tokio::fs::metadata(&name).await.ok()?)?;
    if made < modified(tokio::fs::metadata(path).await.ok()?)? {
        return None;
    }
    tokio::fs::read(name).await.ok()
}

/// Serve a file below `root` for `request` at the URL path `url_path` (`/` →
/// `index`), compressed if there is such a variant, or `304` if the client
/// has it. Paths that do not name a file with an extension fall back to
/// `fallback` (single-page apps). `None` when nothing matches. Traversal
/// (`..`, backslashes, NUL, hidden files) is refused.
pub async fn static_file(
    request: &Request,
    root: &std::path::Path,
    url_path: &str,
    index: &str,
    fallback: Option<&str>,
) -> Option<Response> {
    let decoded = percent_decode(url_path)?;
    let relative = decoded.trim_start_matches('/');
    let relative = if relative.is_empty() { index } else { relative };
    if relative.contains(['\\', '\0'])
        || relative
            .split('/')
            .any(|seg| seg.is_empty() || seg.starts_with('.'))
    {
        return None;
    }
    let (name, body) = match tokio::fs::read(root.join(relative)).await {
        Ok(body) => (relative.to_owned(), body),
        Err(_) => {
            let last = relative.rsplit('/').next().unwrap_or_default();
            let fallback = fallback.filter(|_| !last.contains('.'))?;
            (
                fallback.to_owned(),
                tokio::fs::read(root.join(fallback)).await.ok()?,
            )
        }
    };
    let cache = if name.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    // Of the content: a build that sets all times to one value (packages,
    // images) must not make two versions look the same.
    let hash: String = <sha2::Sha256 as sha2::Digest>::digest(&body)[..12]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let mut sent = (body, None);
    for (coding, extension) in [("br", ".br"), ("gzip", ".gz")] {
        if request.accepts_encoding(coding)
            && let Some(compressed) = variant(&root.join(&name), extension).await
        {
            sent = (compressed, Some(coding));
            break;
        }
    }
    let (body, coding) = sent;
    let etag = match coding {
        Some(coding) => format!("\"{hash}-{coding}\""),
        None => format!("\"{hash}\""),
    };
    let mut response = if request.has_version(&etag) {
        Response::empty(304)
    } else {
        Response::new(200, content_type(&name), body)
    };
    if let Some(coding) = coding.filter(|_| response.status == 200) {
        response = response.with("Content-Encoding", coding);
    }
    Some(
        response
            .with("Cache-Control", cache)
            .with("ETag", &etag)
            .with("Vary", "Accept-Encoding")
            .with("X-Content-Type-Options", "nosniff"),
    )
}

/// Percent-decode a URL component (`+` is left alone). `None` on invalid
/// escapes or non-UTF-8 output.
#[must_use]
pub fn percent_decode(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = s.get(i + 1..i + 3)?;
            // `from_str_radix` would also accept a sign (`%+1`).
            if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Percent-encode everything but RFC 3986 unreserved characters.
#[must_use]
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    struct Echo;

    impl Service for Echo {
        fn body_limit(&self, _method: &str, path: &str) -> usize {
            if path == "/small" { 4 } else { 1024 }
        }
        fn handle(self: Arc<Self>, request: Request) -> BoxFuture {
            Box::pin(async move {
                if request.path == "/stream" {
                    let source = Box::new(std::io::Cursor::new(b"streamed".to_vec()));
                    return Response::streamed(200, "text/plain", 8, source);
                }
                Response::text(
                    200,
                    &format!(
                        "{} {} q={} body={}",
                        request.method,
                        request.path,
                        request.query,
                        String::from_utf8_lossy(&request.body)
                    ),
                )
            })
        }
    }

    async fn roundtrip(raw: &[u8]) -> String {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let task = tokio::spawn(connection(server, peer, false, Arc::new(Echo)));
        client.write_all(raw).await.unwrap();
        let mut out = Vec::new();
        client.read_to_end(&mut out).await.unwrap();
        task.await.unwrap();
        String::from_utf8(out).unwrap()
    }

    #[tokio::test]
    async fn requests_are_parsed_and_bounded() {
        let ok =
            roundtrip(b"POST /x?a=1 HTTP/1.1\r\nHost: h\r\nContent-Length: 5\r\n\r\nhello").await;
        assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
        assert!(ok.ends_with("POST /x q=a=1 body=hello\n"), "{ok}");

        let big = roundtrip(b"POST /small HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello").await;
        assert!(big.starts_with("HTTP/1.1 413"), "{big}");

        let chunked = roundtrip(
            b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        )
        .await;
        assert!(chunked.starts_with("HTTP/1.1 411"), "{chunked}");

        let cont =
            roundtrip(b"PUT /x HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\nhi")
                .await;
        assert!(
            cont.starts_with("HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200"),
            "{cont}"
        );

        let head = roundtrip(b"HEAD /x HTTP/1.1\r\n\r\n").await;
        assert!(head.ends_with("\r\n\r\n"), "no body for HEAD: {head}");

        // The length of a streamed body, with and without the body.
        for (method, end) in [("GET", "\r\n\r\nstreamed"), ("HEAD", "\r\n\r\n")] {
            let got = roundtrip(format!("{method} /stream HTTP/1.1\r\n\r\n").as_bytes()).await;
            assert!(got.contains("Content-Length: 8\r\n"), "{got}");
            assert!(got.ends_with(end), "{got}");
        }

        let junk = roundtrip(b"GARBAGE\r\n\r\n").await;
        assert!(junk.starts_with("HTTP/1.1 400"), "{junk}");
    }

    struct Guarded;

    impl Service for Guarded {
        fn body_limit(&self, _method: &str, _path: &str) -> usize {
            1 << 30
        }
        fn authorize_body(&self, request: &Request) -> Result<Option<String>, Response> {
            match request.header("authorization") {
                Some(who) => Ok(Some(who.to_owned())),
                None => Err(Response::text(401, "authentication required")),
            }
        }
        fn handle(self: Arc<Self>, request: Request) -> BoxFuture {
            Box::pin(async move {
                Response::text(
                    200,
                    &format!("{:?} {}", request.principal, request.body.len()),
                )
            })
        }
    }

    #[tokio::test]
    async fn bodies_are_refused_before_authentication() {
        // A 1 GiB declaration without credentials is answered at once: no
        // body is awaited, nothing is buffered, no `100 Continue` is sent.
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let task = tokio::spawn(connection(server, peer, false, Arc::new(Guarded)));
        client
            .write_all(b"POST /upload HTTP/1.1\r\nExpect: 100-continue\r\nContent-Length: 1073741824\r\n\r\n")
            .await
            .unwrap();
        let mut out = Vec::new();
        tokio::time::timeout(Duration::from_secs(2), client.read_to_end(&mut out))
            .await
            .unwrap()
            .unwrap();
        task.await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.starts_with("HTTP/1.1 401"), "{out}");

        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let task = tokio::spawn(connection(server, peer, false, Arc::new(Guarded)));
        client
            .write_all(
                b"POST /upload HTTP/1.1\r\nAuthorization: alice\r\nContent-Length: 3\r\n\r\nabc",
            )
            .await
            .unwrap();
        let mut out = Vec::new();
        client.read_to_end(&mut out).await.unwrap();
        task.await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.ends_with("Some(\"alice\") 3\n"), "{out}");
    }

    #[test]
    fn connection_slots_are_bounded_per_source() {
        let slots = Arc::new(Slots::default());
        let a: SocketAddr = "[2001:db8::1]:1".parse().unwrap();
        let b: SocketAddr = "[2001:db8::2]:1".parse().unwrap();
        let held: Vec<_> = (0..MAX_CONNECTIONS_PER_SOURCE)
            .map(|_| ConnectionSlot::take(&slots, a, MAX_CONNECTIONS_PER_SOURCE).unwrap())
            .collect();
        assert!(
            ConnectionSlot::take(&slots, b, MAX_CONNECTIONS_PER_SOURCE).is_none(),
            "same /64"
        );
        drop(held);
        assert!(slots.per_source.is_empty());
        assert!(ConnectionSlot::take(&slots, b, MAX_CONNECTIONS_PER_SOURCE).is_some());
    }

    /// A GET request with `headers`.
    fn get_with(headers: &[(&str, &str)]) -> Request {
        Request {
            method: "GET".to_owned(),
            path: "/".to_owned(),
            query: String::new(),
            headers: headers
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            body: Vec::new(),
            peer: "127.0.0.1:1".parse().unwrap(),
            secure: false,
            kx: None,
            principal: None,
            raw: Vec::new(),
        }
    }

    fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
        response
            .headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn a_range_names_a_part() {
        let part = |start, len| ByteRange::Part { start, len };
        for (range, want) in [
            ("bytes=0-0", part(0, 1)),
            ("bytes=2-5", part(2, 4)),
            ("bytes=5-", part(5, 5)),
            ("bytes=5-999", part(5, 5)),
            ("bytes=-3", part(7, 3)),
            ("bytes=-99", part(0, 10)),
            ("bytes=10-", ByteRange::Unsatisfiable),
            ("bytes=-0", ByteRange::Unsatisfiable),
            ("bytes=0-18446744073709551615", part(0, 10)),
            // Not understood: all of it, as RFC 9110 allows.
            ("bytes=5-2", ByteRange::Full),
            ("bytes=0-1,3-4", ByteRange::Full),
            ("bytes=+1-2", ByteRange::Full),
            ("bytes=99999999999999999999-", ByteRange::Full),
            ("bytes=", ByteRange::Full),
            ("items=0-1", ByteRange::Full),
        ] {
            let request = get_with(&[("range", range)]);
            assert_eq!(request.byte_range(10, "\"a\""), want, "{range}");
        }
        // Resuming a download of a version that is gone starts over.
        let resume = |tag| get_with(&[("range", "bytes=5-"), ("if-range", tag)]);
        assert_eq!(resume("\"a\"").byte_range(10, "\"a\""), part(5, 5));
        assert_eq!(resume("\"b\"").byte_range(10, "\"a\""), ByteRange::Full);
        assert_eq!(
            get_with(&[("range", "bytes=0-")]).byte_range(0, "\"a\""),
            ByteRange::Unsatisfiable
        );
    }

    #[tokio::test]
    async fn static_files_are_sent_compressed_and_only_once() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        std::fs::write(dir.join("app.js"), "plain").unwrap();
        std::fs::write(dir.join("app.js.gz"), "gzipped").unwrap();
        std::fs::write(dir.join("app.js.br"), "brotli").unwrap();
        let get = async |headers: &[(&str, &str)]| {
            static_file(&get_with(headers), dir, "/app.js", "index.html", None)
                .await
                .unwrap()
        };
        let mut tags = std::collections::HashSet::new();
        for (accepts, body, coding) in [
            ("gzip, deflate, br", "brotli", Some("br")),
            ("gzip", "gzipped", Some("gzip")),
            ("br;q=0, gzip;q=0.5", "gzipped", Some("gzip")),
            ("identity", "plain", None),
        ] {
            let got = get(&[("accept-encoding", accepts)]).await;
            assert_eq!(got.body, body.as_bytes(), "{accepts}");
            assert_eq!(header(&got, "Content-Encoding"), coding);
            assert_eq!(header(&got, "Vary"), Some("Accept-Encoding"));
            assert!(
                header(&got, "Content-Type")
                    .unwrap()
                    .starts_with("text/javascript")
            );
            let tag = header(&got, "ETag").unwrap().to_owned();
            // The client has it.
            let again = [
                ("accept-encoding", accepts),
                ("if-none-match", tag.as_str()),
            ];
            let again = get(&again).await;
            assert_eq!((again.status, again.body.len()), (304, 0));
            assert_eq!(header(&again, "ETag"), Some(tag.as_str()));
            let head = String::from_utf8(again.head_bytes(false)).unwrap();
            assert!(!head.contains("Content-Length"), "{head}");
            tags.insert(tag);
        }
        assert_eq!(tags.len(), 3, "a tag names one encoding");
        assert_eq!(get(&[("if-none-match", "\"old\"")]).await.status, 200);

        // A file changed by hand is not hidden by its old variants.
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        for name in ["app.js.gz", "app.js.br"] {
            let file = std::fs::File::options()
                .write(true)
                .open(dir.join(name))
                .unwrap();
            file.set_modified(old).unwrap();
        }
        let got = get(&[("accept-encoding", "gzip, br")]).await;
        assert_eq!(got.body, b"plain");

        // Nor is a large JSON file compressed again on its way out.
        std::fs::write(dir.join("app.js.map"), "{}").unwrap();
        std::fs::write(dir.join("app.js.map.br"), vec![7; 5000]).unwrap();
        let request = get_with(&[("accept-encoding", "gzip, br")]);
        let got = static_file(&request, dir, "/app.js.map", "index.html", None)
            .await
            .unwrap()
            .compressed(true);
        assert_eq!(header(&got, "Content-Type"), Some("application/json"));
        assert_eq!(header(&got, "Content-Encoding"), Some("br"));
        assert_eq!(got.body, vec![7; 5000]);
    }

    #[test]
    fn a_large_json_answer_is_compressed() {
        use std::io::Read as _;
        let value = serde_json::json!({ "list": vec!["entry"; 1000] });
        let sent = Response::json(200, &value).compressed(true);
        assert_eq!(header(&sent, "Content-Encoding"), Some("gzip"));
        assert!(sent.body.len() < 500);
        let mut text = String::new();
        flate2::read::GzDecoder::new(&sent.body[..])
            .read_to_string(&mut text)
            .unwrap();
        assert_eq!(text, value.to_string());

        let plain = Response::json(200, &value).compressed(false);
        assert_eq!(plain.body, value.to_string().as_bytes());
        assert_eq!(header(&plain, "Vary"), Some("Accept-Encoding"));
        for other in [
            Response::json(200, &serde_json::json!({"ok": true})),
            Response::new(200, "image/png", vec![0; 5000]),
        ] {
            assert_eq!(header(&other.compressed(true), "Content-Encoding"), None);
        }
    }

    #[tokio::test]
    async fn static_files_refuse_traversal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<p>hi").unwrap();
        std::fs::write(dir.join("assets/app.js"), "x").unwrap();
        let get = |p: &'static str| {
            let dir = dir.clone();
            let request = get_with(&[]);
            async move { static_file(&request, &dir, p, "index.html", Some("index.html")).await }
        };
        assert_eq!(get("/").await.unwrap().body, b"<p>hi");
        let js = get("/assets/app.js").await.unwrap();
        assert!(
            js.headers
                .iter()
                .any(|(k, v)| k == "Cache-Control" && v.contains("immutable"))
        );
        assert_eq!(
            get("/channel/foo").await.unwrap().body,
            b"<p>hi",
            "SPA fallback"
        );
        assert!(get("/missing.js").await.is_none());
        assert!(get("/../etc/passwd").await.is_none());
        assert!(get("/%2e%2e/etc/passwd").await.is_none());
        assert!(get("/.git/config").await.is_none());
    }

    #[test]
    fn percent_coding_roundtrips() {
        assert_eq!(percent_encode("a b/ä"), "a%20b%2F%C3%A4");
        assert_eq!(percent_decode("a%20b%2F%C3%A4").as_deref(), Some("a b/ä"));
        assert_eq!(percent_decode("%zz"), None);
        assert_eq!(percent_decode("%+1"), None, "no sign in an escape");
    }
}
