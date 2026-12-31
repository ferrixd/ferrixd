//! Outbound TLS for the daemon's own clients (SMTP, ACME, object storage,
//! plugin HTTP): one shared `rustls` client configuration verifying servers
//! against the compiled-in Mozilla root store, so behaviour does not depend on
//! the host's CA bundle.

use std::sync::{Arc, OnceLock};

use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

/// The shared client configuration (built once, then cached).
///
/// # Errors
///
/// Returns an error if the TLS provider rejects the default protocol set
/// (never the case for the compiled-in `ring` provider).
pub fn client_config() -> std::io::Result<Arc<rustls::ClientConfig>> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    if let Some(config) = CONFIG.get() {
        return Ok(config.clone());
    }
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = Arc::new(trusting(roots)?);
    Ok(CONFIG.get_or_init(|| config).clone())
}

/// A client configuration that trusts the authorities in `pem`, and no other.
///
/// # Errors
///
/// Returns an error if there is no certificate in `pem`, or one that is none.
pub fn client_config_trusting(pem: &[u8]) -> std::io::Result<Arc<rustls::ClientConfig>> {
    use rustls::pki_types::pem::PemObject as _;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls::pki_types::CertificateDer::pem_slice_iter(pem) {
        let cert = cert.map_err(|_| invalid("not a PEM certificate"))?;
        roots.add(cert).map_err(std::io::Error::other)?;
    }
    if roots.is_empty() {
        return Err(invalid("no certificate in it"));
    }
    trusting(roots).map(Arc::new)
}

fn trusting(roots: rustls::RootCertStore) -> std::io::Result<rustls::ClientConfig> {
    // Hybrid post-quantum groups first (see `crate::pqtls`); servers without
    // them negotiate classical ECDHE as before.
    Ok(
        rustls::ClientConfig::builder_with_provider(crate::pqtls::provider_arc(
            crate::pqtls::PostQuantum::Prefer,
        ))
        .with_safe_default_protocol_versions()
        .map_err(std::io::Error::other)?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    )
}

/// Wrap `stream` in TLS to `host`, verifying its certificate chain and name.
///
/// # Errors
///
/// Returns an I/O error if `host` is not a valid server name or the handshake
/// fails (including certificate verification).
pub async fn connect_tls<S>(host: &str, stream: S) -> std::io::Result<TlsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    connect_tls_with(&client_config()?, host, stream).await
}

/// [`connect_tls`] with another client configuration.
///
/// # Errors
///
/// As [`connect_tls`].
pub async fn connect_tls_with<S>(
    config: &Arc<rustls::ClientConfig>,
    host: &str,
    stream: S,
) -> std::io::Result<TlsStream<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let name = ServerName::try_from(host.to_owned())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    TlsConnector::from(config.clone())
        .connect(name, stream)
        .await
}

// ---------------------------------------------------------------------------
// A minimal HTTP/1.1 client
// ---------------------------------------------------------------------------

/// An HTTP response.
#[derive(Debug, Clone)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// Headers, names lower-cased, in arrival order.
    pub headers: Vec<(String, String)>,
    /// The (de-chunked) body.
    pub body: Vec<u8>,
}

impl Response {
    /// The first header named `name` (case-insensitive).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
    }

    /// Whether the status is 2xx.
    #[must_use]
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// A parsed `http://` or `https://` URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    /// `true` for https.
    pub tls: bool,
    /// Host name or address (IPv6 without brackets).
    pub host: String,
    /// Port (default 80/443).
    pub port: u16,
    /// Path and query, starting with `/`.
    pub path: String,
}

impl Url {
    /// Parse an absolute http(s) URL.
    ///
    /// # Errors
    ///
    /// Returns an error for other schemes or a malformed authority.
    pub fn parse(url: &str) -> std::io::Result<Self> {
        let bad = |what: &str| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("{what}: {url}"))
        };
        let (tls, rest) = if let Some(rest) = url.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(bad("unsupported URL scheme"));
        };
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], rest[i..].to_owned()),
            Some(i) => (&rest[..i], format!("/{}", &rest[i..])),
            None => (rest, "/".to_owned()),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(bad("invalid URL authority"));
        }
        // The path goes into the request line verbatim: no whitespace, no
        // control characters (a CR/LF would start a new header or request).
        if path.bytes().any(|b| b <= b' ' || b == 0x7f)
            || authority.bytes().any(|b| b <= b' ' || b == 0x7f)
        {
            return Err(bad("invalid character in URL"));
        }
        let default_port = if tls { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (host, after) = v6
                .split_once(']')
                .ok_or_else(|| bad("invalid IPv6 literal"))?;
            let port = match after.strip_prefix(':') {
                Some(p) => p.parse().map_err(|_| bad("invalid port"))?,
                None => default_port,
            };
            (host.to_owned(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_owned(), p.parse().map_err(|_| bad("invalid port"))?),
                None => (authority.to_owned(), default_port),
            }
        };
        Ok(Self {
            tls,
            host,
            port,
            path,
        })
    }

    /// The `Host:` header value.
    #[must_use]
    pub fn host_header(&self) -> String {
        let default = if self.tls { 443 } else { 80 };
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }
}

/// Limits for one request.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Whole-exchange timeout.
    pub timeout: std::time::Duration,
    /// Largest accepted response body.
    pub max_body: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            timeout: std::time::Duration::from_secs(30),
            max_body: 4 * 1024 * 1024,
        }
    }
}

/// Perform one HTTP/1.1 request (`Connection: close`).
///
/// # Errors
///
/// Returns an I/O error on connect/TLS/protocol failure, timeout, or an
/// oversized response.
pub async fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limits: Limits,
) -> std::io::Result<Response> {
    let url = Url::parse(url)?;
    tokio::time::timeout(limits.timeout, async {
        let tcp = tokio::net::TcpStream::connect((url.host.as_str(), url.port)).await?;
        if url.tls {
            let tls = connect_tls(&url.host, tcp).await?;
            exchange(tls, method, &url, headers, body, limits.max_body).await
        } else {
            exchange(tcp, method, &url, headers, body, limits.max_body).await
        }
    })
    .await
    .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP request timed out"))?
}

/// Like [`request`], over TLS as `config` says.
///
/// # Errors
///
/// As [`request`].
pub async fn request_with(
    config: &Arc<rustls::ClientConfig>,
    method: &str,
    url: &Url,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limits: Limits,
) -> std::io::Result<Response> {
    within(limits.timeout, async {
        let tcp = tokio::net::TcpStream::connect((url.host.as_str(), url.port)).await?;
        let tls = connect_tls_with(config, &url.host, tcp).await?;
        exchange(tls, method, url, headers, body, limits.max_body).await
    })
    .await
}

/// Like [`request`], for a URL a user supplied (Web Push endpoints): only
/// `https://`, and only to a host that resolves exclusively to public
/// addresses — never loopback, private, link-local or CGNAT space. The
/// connection goes to the address that was checked, so a DNS answer cannot
/// change between the check and the connect.
///
/// # Errors
///
/// Returns an error for a non-https URL, a host with a non-public address,
/// or any failure of [`request`].
pub async fn request_public(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    limits: Limits,
) -> std::io::Result<Response> {
    let parsed = Url::parse(url)?;
    within(limits.timeout, async {
        let tcp = connect_public(&parsed).await?;
        let tls = connect_tls(&parsed.host, tcp).await?;
        exchange(tls, method, &parsed, headers, body, limits.max_body).await
    })
    .await
}

/// How long the addresses of our own names are used again.
const OWN_FOR: std::time::Duration = std::time::Duration::from_secs(300);
/// How long to wait for the addresses of one of our names.
const OWN_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// What [`fetch_public`] never asks: this server, also where it is reached
/// through NAT or a proxy and does not have its public address itself, and
/// what its operator blocked.
#[derive(Debug, Default)]
pub struct OffLimits {
    /// Names (or addresses) of this server.
    own: Vec<String>,
    /// Addresses, ranges, and masks of host names.
    blocked: Vec<String>,
    /// The addresses of `own`, and since when.
    known: tokio::sync::Mutex<Option<(std::time::Instant, Vec<std::net::IpAddr>)>>,
}

/// `host` as names are compared.
fn plain_name(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// What the DNS says about one of our names.
enum Own {
    Has(Vec<std::net::IpAddr>),
    /// There is no such name, or it has no address.
    Nothing,
    /// It did not answer.
    Unknown,
}

/// Whether a lookup failed because the name has no address. The standard
/// library passes on only the text of `getaddrinfo`: glibc, musl, the BSDs with
/// macOS, and Windows.
fn no_such_name(error: &std::io::Error) -> bool {
    let text = error.to_string();
    [
        "Name or service not known",
        "No address associated with",
        "Name does not resolve",
        "Name has no usable address",
        "nodename nor servname provided",
        "No such host is known",
    ]
    .iter()
    .any(|known| text.contains(known))
}

impl OffLimits {
    /// This server is called `own`, and `blocked` is not to be asked, either.
    #[must_use]
    pub fn new(own: &[String], blocked: &[String]) -> Self {
        let plain = |list: &[String]| list.iter().map(|n| plain_name(n)).collect();
        Self {
            own: plain(own),
            blocked: plain(blocked),
            known: tokio::sync::Mutex::default(),
        }
    }

    /// The addresses our names have in the DNS; `None` if it did not answer
    /// for one of them and never did before.
    async fn own_addresses(&self) -> Option<Vec<std::net::IpAddr>> {
        let mut known = self.known.lock().await;
        if let Some((since, addresses)) = &*known
            && since.elapsed() < OWN_FOR
        {
            return Some(addresses.clone());
        }
        let mut lookups = tokio::task::JoinSet::new();
        for name in self.own.clone() {
            lookups.spawn(async move {
                let lookup = tokio::net::lookup_host((name, 443));
                let found = tokio::time::timeout(OWN_WAIT, lookup).await;
                match found {
                    Ok(Ok(all)) => Own::Has(all.map(|a| a.ip().to_canonical()).collect()),
                    Ok(Err(e)) if no_such_name(&e) => Own::Nothing,
                    _ => Own::Unknown,
                }
            });
        }
        let mut addresses = Vec::new();
        let (mut failed, mut unknown) = (false, false);
        while let Some(found) = lookups.join_next().await {
            match found.unwrap_or(Own::Unknown) {
                Own::Has(found) => addresses.extend(found),
                Own::Nothing => failed = true,
                Own::Unknown => (failed, unknown) = (true, true),
            }
        }
        match known.take() {
            // What a name had before counts while the DNS does not answer.
            Some((_, before)) if failed => addresses.extend(before),
            None if unknown => return None,
            _ => {}
        }
        addresses.sort();
        addresses.dedup();
        *known = Some((std::time::Instant::now(), addresses.clone()));
        Some(addresses)
    }

    /// Whether `host`, which has the addresses `addrs`, is not to be asked.
    async fn refuses(&self, host: &str, addrs: &[std::net::SocketAddr]) -> bool {
        let host = plain_name(host);
        let mut ips = addrs.iter().map(|a| a.ip());
        let blocked = self.blocked.iter().any(|entry| {
            crate::mask::Cidr::parse(entry).map_or_else(
                || crate::mask::matches(entry, &host),
                |range| ips.clone().any(|ip| range.contains(ip)),
            )
        });
        if blocked || self.own.contains(&host) {
            return true;
        }
        // Not knowing where this server is, nobody is asked.
        self.own_addresses()
            .await
            .is_none_or(|own| ips.any(|ip| own.contains(&ip.to_canonical())))
    }
}

/// `GET` a page or picture a user linked to: like [`request_public`], also
/// not from this machine itself or what is `off_limits`, and with a body
/// longer than `limits.max_body` cut off there.
///
/// # Errors
///
/// Fails like [`request_public`].
pub async fn fetch_public(
    url: &str,
    headers: &[(&str, &str)],
    limits: Limits,
    off_limits: &OffLimits,
) -> std::io::Result<Response> {
    let parsed = Url::parse(url)?;
    within(limits.timeout, async {
        let addrs = public_addresses(&parsed).await?;
        if off_limits.refuses(&parsed.host, &addrs).await {
            return Err(refused("the host is off limits"));
        }
        let tcp = tokio::net::TcpStream::connect(addrs.as_slice()).await?;
        // A public address of our own reaches services meant for this
        // machine only.
        if tcp.local_addr()?.ip() == tcp.peer_addr()?.ip() {
            return Err(refused("the host is this machine"));
        }
        let mut tls = connect_tls(&parsed.host, tcp).await?;
        send_request(&mut tls, "GET", &parsed, headers, None).await?;
        read_response(tls, "GET", limits.max_body, true).await
    })
    .await
}

fn refused(what: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::PermissionDenied, what.to_owned())
}

async fn within<T>(
    limit: std::time::Duration,
    work: impl Future<Output = std::io::Result<T>>,
) -> std::io::Result<T> {
    tokio::time::timeout(limit, work)
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "HTTP request timed out"))?
}

/// Connect to the host of an `https://` URL if all its addresses are public:
/// to an address that was checked.
async fn connect_public(url: &Url) -> std::io::Result<tokio::net::TcpStream> {
    tokio::net::TcpStream::connect(public_addresses(url).await?.as_slice()).await
}

/// The addresses of the host of an `https://` URL, if all are public.
async fn public_addresses(url: &Url) -> std::io::Result<Vec<std::net::SocketAddr>> {
    if !url.tls {
        return Err(refused("only https:// URLs are allowed"));
    }
    let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((url.host.as_str(), url.port))
        .await?
        .collect();
    if addrs.is_empty() || !addrs.iter().all(|a| crate::dnsbl::is_public(a.ip())) {
        return Err(refused(
            "the host does not resolve to public addresses only",
        ));
    }
    Ok(addrs)
}

/// Run one request over an established stream (also the test entry point).
///
/// # Errors
///
/// Returns an I/O error on protocol failure or an oversized response.
pub async fn exchange<S>(
    mut stream: S,
    method: &str,
    url: &Url,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    max_body: usize,
) -> std::io::Result<Response>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    send_request(&mut stream, method, url, headers, body).await?;
    read_response(stream, method, max_body, false).await
}

fn invalid(what: &str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_owned())
}

async fn send_request<S>(
    stream: &mut S,
    method: &str,
    url: &Url,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let mut head = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n",
        url.path,
        url.host_header(),
    );
    // A caller that must not reveal the version names its own agent.
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
    {
        head.push_str(concat!(
            "User-Agent: ferrixd/",
            env!("CARGO_PKG_VERSION"),
            "\r\n"
        ));
    }
    for (name, value) in headers {
        if name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            return Err(invalid("line break in an HTTP header"));
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    if let Some(body) = body {
        stream.write_all(body).await?;
    }
    stream.flush().await
}

/// Read a response. One longer than `max_body` is an error, or with `cut`,
/// is cut off there.
async fn read_response<S>(
    mut stream: S,
    method: &str,
    max_body: usize,
    cut: bool,
) -> std::io::Result<Response>
where
    S: AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    // Read everything (the server closes); bound the total size.
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(n) => n,
            // Many sites end TLS without saying so.
            Err(_) if cut && !raw.is_empty() => 0,
            Err(err) => return Err(err),
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
        if raw.len() > max_body + 64 * 1024 {
            if cut {
                break;
            }
            return Err(invalid("HTTP response too large"));
        }
    }
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| invalid("truncated HTTP response head"))?;
    let head = std::str::from_utf8(&raw[..split]).map_err(|_| invalid("non-UTF-8 HTTP head"))?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status: u16 = status_line
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| invalid("malformed HTTP status line"))?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));
    if chunked {
        body = dechunk(&body, cut).ok_or_else(|| invalid("malformed chunked body"))?;
    } else if let Some(len) = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok())
    {
        // A connection cut short must not pass for a complete body (an
        // object-store download would otherwise be served truncated).
        let bodiless =
            method.eq_ignore_ascii_case("HEAD") || matches!(status, 100..=199 | 204 | 304);
        if body.len() < len && !bodiless && !cut {
            return Err(invalid("truncated HTTP response body"));
        }
        body.truncate(len);
    }
    if cut {
        body.truncate(max_body);
    } else if body.len() > max_body {
        return Err(invalid("HTTP response too large"));
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}

/// Decode a `Transfer-Encoding: chunked` body; with `cut`, as much as is
/// there of one that was cut off.
fn dechunk(mut data: &[u8], cut: bool) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let cut_off = |out: Vec<u8>| cut.then_some(out);
    loop {
        let Some(line_end) = data.windows(2).position(|w| w == b"\r\n") else {
            return cut_off(out);
        };
        let size_text = std::str::from_utf8(&data[..line_end]).ok()?;
        let size = usize::from_str_radix(size_text.split(';').next()?.trim(), 16).ok()?;
        data = &data[line_end + 2..];
        if size == 0 {
            return Some(out);
        }
        let Some(chunk) = data.get(..size) else {
            out.extend_from_slice(data);
            return cut_off(out);
        };
        out.extend_from_slice(chunk);
        match data.get(size.checked_add(2)?..) {
            Some(rest) => data = rest,
            None => return cut_off(out),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn this_server_and_what_is_blocked_are_not_asked() {
        let list =
            |entries: &[&str]| -> Vec<String> { entries.iter().map(|e| (*e).to_owned()).collect() };
        // (An address is its own name, so that no test needs the DNS.)
        let off = OffLimits::new(
            &list(&["Chat.Example", "9.9.9.9", "2620:fe::9"]),
            &list(&[
                "8.8.0.0/16",
                "2001:4860::/32",
                "1.0.0.1",
                "*.intern.example",
            ]),
        );
        let at = |ips: &[&str]| -> Vec<std::net::SocketAddr> {
            ips.iter()
                .map(|ip| (ip.parse::<std::net::IpAddr>().unwrap(), 443).into())
                .collect()
        };
        for (host, ips) in [
            ("chat.example", ["1.1.1.1"].as_slice()),
            ("CHAT.example.", &["1.1.1.1"]),
            // Another name for us, as seen from outside a NAT.
            ("evil.example", &["9.9.9.9"]),
            ("evil.example", &["1.1.1.1", "2620:fe::9"]),
            ("evil.example", &["::ffff:9.9.9.9"]),
            ("evil.example", &["1.1.1.1", "8.8.4.4"]),
            ("evil.example", &["2001:4860::8888"]),
            ("evil.example", &["1.0.0.1"]),
            ("wiki.Intern.example.", &["1.1.1.1"]),
        ] {
            assert!(off.refuses(host, &at(ips)).await, "{host} {ips:?}");
        }
        assert!(
            !off.refuses("site.example", &at(&["1.1.1.1", "2606::1"]))
                .await
        );
        // The whole way, before any connection is made.
        for url in ["https://9.9.9.9/x", "https://1.0.0.1/x"] {
            let err = fetch_public(url, &[], Limits::default(), &off).await;
            let err = err.unwrap_err();
            assert_eq!(err.to_string(), "the host is off limits", "{url}");
        }
    }

    #[tokio::test]
    async fn own_addresses_outlast_a_failure_of_the_dns() {
        let ago = std::time::Instant::now().checked_sub(OWN_FOR);
        let before: std::net::IpAddr = "9.9.9.9".parse().unwrap();
        // No lookup of this name can succeed, and none says it has no address.
        let off = OffLimits::new(&["no\0name".to_owned()], &[]);
        *off.known.lock().await = ago.map(|then| (then, vec![before]));
        assert_eq!(off.own_addresses().await, Some(vec![before]));
    }

    #[tokio::test]
    async fn nobody_is_asked_while_our_own_addresses_are_unknown() {
        let other = ["9.9.9.9:443".parse().unwrap()];
        let off = OffLimits::new(&["192.0.2.1".to_owned(), "no\0name".to_owned()], &[]);
        assert!(off.refuses("a.example", &other).await);
        assert!(off.known.lock().await.is_none(), "it is asked again");
        let off = OffLimits::new(&["192.0.2.1".to_owned()], &[]);
        assert!(!off.refuses("a.example", &other).await);
    }

    #[test]
    fn a_name_without_an_address_is_told_from_a_silent_dns() {
        let failed = |why: &str| {
            let text = format!("failed to lookup address information: {why}");
            no_such_name(&std::io::Error::other(text))
        };
        assert!(failed("Name or service not known"));
        assert!(failed("nodename nor servname provided, or not known"));
        assert!(!failed("Temporary failure in name resolution"));
        assert!(!failed("Try again"));
    }

    #[tokio::test]
    async fn public_requests_refuse_plain_http_and_private_addresses() {
        let limits = Limits {
            timeout: std::time::Duration::from_secs(2),
            max_body: 1024,
        };
        for url in [
            "http://push.example/x",
            "https://127.0.0.1:9/x",
            "https://[::1]:9/x",
            "https://10.0.0.1/x",
            "https://localhost:9/x",
        ] {
            let err = request_public("POST", url, &[], None, limits)
                .await
                .unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{url}: {err}"
            );
            let err = fetch_public(url, &[], limits, &OffLimits::default())
                .await
                .unwrap_err();
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::PermissionDenied,
                "{url}: {err}"
            );
        }
    }

    #[test]
    fn urls_parse_with_defaults_and_v6() {
        let u = Url::parse("https://acme.example/dir?x=1").unwrap();
        assert_eq!(
            (u.tls, u.host.as_str(), u.port, u.path.as_str()),
            (true, "acme.example", 443, "/dir?x=1")
        );
        let u = Url::parse("http://[::1]:8080").unwrap();
        assert_eq!(
            (u.host.as_str(), u.port, u.path.as_str()),
            ("::1", 8080, "/")
        );
        assert_eq!(u.host_header(), "[::1]:8080");
        assert!(Url::parse("ftp://x").is_err());
        assert!(Url::parse("http://user@host/").is_err());
    }

    #[tokio::test]
    async fn exchange_decodes_chunked_bodies() {
        let (client, mut server) = tokio::io::duplex(8192);
        let task = tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let n = server.read(&mut buf).await.unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            server
                .write_all(b"HTTP/1.1 201 Created\r\nReplay-Nonce: abc\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n")
                .await
                .unwrap();
            request
        });
        let url = Url::parse("http://h.test/p").unwrap();
        let resp = exchange(
            client,
            "POST",
            &url,
            &[("Content-Type", "text/plain")],
            Some(b"hi"),
            1024,
        )
        .await
        .unwrap();
        assert_eq!(resp.status, 201);
        assert_eq!(resp.header("replay-nonce"), Some("abc"));
        assert_eq!(resp.body, b"hello world");
        let request = task.await.unwrap();
        assert!(
            request.starts_with("POST /p HTTP/1.1\r\nHost: h.test\r\n"),
            "{request}"
        );
        assert!(request.contains("Content-Length: 2\r\n\r\nhi"), "{request}");
    }

    #[tokio::test]
    async fn a_truncated_body_is_an_error() {
        let (client, mut server) = tokio::io::duplex(8192);
        tokio::spawn(async move {
            let mut buf = vec![0u8; 4096];
            let _ = server.read(&mut buf).await.unwrap();
            server
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nhello")
                .await
                .unwrap();
        });
        let url = Url::parse("http://h.test/").unwrap();
        let err = exchange(client, "GET", &url, &[], None, 1024)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn a_page_is_cut_off_at_the_limit() {
        let page = "x".repeat(200_000);
        let sized = format!("HTTP/1.1 200 OK\r\nContent-Length: 200000\r\n\r\n{page}");
        let chunked = format!(
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n30d40\r\n{page}\r\n0\r\n\r\n"
        );
        for answer in [sized, chunked] {
            let read = read_response(answer.as_bytes(), "GET", 1000, true).await;
            assert_eq!(read.unwrap().body.len(), 1000);
            let read = read_response(answer.as_bytes(), "GET", 1000, false).await;
            assert!(read.is_err(), "too large where nothing may be left out");
        }
    }

    #[test]
    fn urls_with_line_breaks_or_spaces_are_refused() {
        assert!(Url::parse("https://h/x HTTP/1.1\r\nX-Evil: 1").is_err());
        assert!(Url::parse("https://h/a b").is_err());
        assert!(Url::parse("https://h\r\n/").is_err());
        assert!(Url::parse("https://h/%0D%0A").is_ok(), "escaped is fine");
    }

    #[tokio::test]
    async fn header_injection_is_refused() {
        let (client, _server) = tokio::io::duplex(64);
        let url = Url::parse("http://h.test/").unwrap();
        let err = exchange(client, "GET", &url, &[("X", "a\r\nEvil: 1")], None, 64)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }
}
