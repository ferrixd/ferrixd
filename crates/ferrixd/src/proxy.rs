//! The address of a client behind a load balancer or a reverse proxy
//! (`[proxy]`).
//!
//! Two ways to say it, both believed only from configured addresses:
//!
//! - the PROXY protocol, versions 1 and 2: a header before the first byte of
//!   the connection (before TLS). A listener cannot guess whether it is
//!   there, so a connection from `protocol_from` must start with it;
//! - an HTTP header (`X-Forwarded-For` or `Forwarded`) from `headers_from`,
//!   for WebSocket connections, uploads and the dashboard.

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use parking_lot::RwLock;
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::config::{ForwardedHeader, ProxyConfig};
use crate::mask::Cidr;

/// Time allowed for the PROXY header.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// First bytes of a version 2 header.
const V2_SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
/// Longest version 1 header, with its CRLF.
const V1_MAX: usize = 107;
/// Longest version 2 payload read (addresses and extra fields).
const V2_MAX: usize = 4096;

/// The proxies whose word about a client's address counts. Clones share the
/// configuration.
#[derive(Debug, Clone, Default)]
pub struct Proxies {
    trusted: Arc<RwLock<Trusted>>,
}

#[derive(Debug, Default)]
struct Trusted {
    protocol: Vec<Cidr>,
    headers: Vec<Cidr>,
    header: ForwardedHeader,
}

impl Proxies {
    /// Replace the configuration (start, `REHASH`).
    pub fn set_config(&self, config: &ProxyConfig) {
        let ranges = |list: &[String]| list.iter().filter_map(|r| Cidr::parse(r)).collect();
        *self.trusted.write() = Trusted {
            protocol: ranges(&config.protocol_from),
            headers: ranges(&config.headers_from),
            header: config.header,
        };
    }

    /// Whether connections from `ip` speak for others.
    #[must_use]
    pub fn is_proxy(&self, ip: IpAddr) -> bool {
        let trusted = self.trusted.read();
        let mut ranges = trusted.protocol.iter().chain(&trusted.headers);
        ranges.any(|r| r.contains(ip))
    }

    /// The client of a new connection from `peer`: read from its PROXY
    /// header if `peer` is a proxy that sends one, else `peer`.
    ///
    /// # Errors
    ///
    /// The header is missing, malformed or late.
    pub async fn accept<S>(&self, stream: &mut S, peer: SocketAddr) -> io::Result<SocketAddr>
    where
        S: AsyncRead + Unpin,
    {
        let peer = crate::connection::canonical_peer(peer);
        let expected = {
            let trusted = self.trusted.read();
            trusted.protocol.iter().any(|r| r.contains(peer.ip()))
        };
        if !expected {
            return Ok(peer);
        }
        let client = tokio::time::timeout(HEADER_TIMEOUT, read_header(stream))
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        Ok(client.map_or(peer, crate::connection::canonical_peer))
    }

    /// The client of an HTTP request from `peer` with `headers` (names in
    /// lower case): the last address the trusted proxies did not add
    /// themselves, or `peer` if it is not one of them.
    pub fn client<'a>(
        &self,
        peer: SocketAddr,
        headers: impl DoubleEndedIterator<Item = (&'a str, &'a str)>,
    ) -> SocketAddr {
        let peer = crate::connection::canonical_peer(peer);
        let trusted = self.trusted.read();
        let is_trusted = |ip: IpAddr| trusted.headers.iter().any(|r| r.contains(ip));
        if !is_trusted(peer.ip()) {
            return peer;
        }
        let wanted = trusted.header.name();
        let mut client = peer;
        // From the last (nearest) hop to the first. A client can put
        // anything in front, so the first address that is no proxy is it.
        for (_, value) in headers.rev().filter(|(name, _)| *name == wanted) {
            for hop in value.rsplit(',') {
                let node = match trusted.header {
                    ForwardedHeader::XForwardedFor => Some(hop.trim()),
                    ForwardedHeader::Forwarded => forwarded_for(hop),
                };
                let Some(ip) = node.and_then(parse_node) else {
                    // Unknown or hidden: the nearest known hop has to do.
                    return client;
                };
                client = crate::connection::canonical_peer(SocketAddr::new(ip, peer.port()));
                if !is_trusted(client.ip()) {
                    return client;
                }
            }
        }
        client
    }
}

/// The `for=` value of one `Forwarded` element.
fn forwarded_for(element: &str) -> Option<&str> {
    element
        .split(';')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| name.trim().eq_ignore_ascii_case("for"))
        .map(|(_, value)| value.trim().trim_matches('"'))
}

/// An address as proxies write it: with or without port, IPv6 in brackets.
fn parse_node(node: &str) -> Option<IpAddr> {
    if let Some(rest) = node.strip_prefix('[') {
        return rest
            .split_once(']')?
            .0
            .parse::<Ipv6Addr>()
            .ok()
            .map(Into::into);
    }
    node.parse()
        .ok()
        .or_else(|| node.parse::<SocketAddr>().ok().map(|a| a.ip()))
}

fn malformed(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("PROXY header: {why}"))
}

/// Read a PROXY header and nothing after it. `None`: the proxy speaks for
/// itself (a health check), or does not know the address.
async fn read_header<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Option<SocketAddr>> {
    // Both versions are longer than this.
    let mut head = [0u8; 12];
    stream.read_exact(&mut head).await?;
    if head == V2_SIGNATURE {
        return read_v2(stream).await;
    }
    if !head.starts_with(b"PROXY ") {
        return Err(malformed("missing"));
    }
    let mut line = head.to_vec();
    while !line.ends_with(b"\r\n") {
        if line.len() >= V1_MAX {
            return Err(malformed("too long"));
        }
        line.push(stream.read_u8().await?);
    }
    parse_v1(std::str::from_utf8(&line).map_err(|_| malformed("not text"))?)
}

fn parse_v1(line: &str) -> io::Result<Option<SocketAddr>> {
    let mut words = line.trim_end_matches("\r\n").split(' ').skip(1);
    let family = words.next().unwrap_or_default();
    if family == "UNKNOWN" {
        return Ok(None);
    }
    let (source, _destination, port) = (words.next(), words.next(), words.next());
    let source: Option<IpAddr> = source.and_then(|s| s.parse().ok());
    let port: Option<u16> = port.and_then(|p| p.parse().ok());
    match (family, source, port) {
        ("TCP4", Some(ip @ IpAddr::V4(_)), Some(port))
        | ("TCP6", Some(ip @ IpAddr::V6(_)), Some(port)) => Ok(Some(SocketAddr::new(ip, port))),
        _ => Err(malformed("bad addresses")),
    }
}

async fn read_v2<S: AsyncRead + Unpin>(stream: &mut S) -> io::Result<Option<SocketAddr>> {
    let command = stream.read_u8().await?;
    let family = stream.read_u8().await?;
    let len = usize::from(stream.read_u16().await?);
    if len > V2_MAX {
        return Err(malformed("too long"));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;
    match command {
        // LOCAL: the proxy's own connection.
        0x20 => return Ok(None),
        0x21 => {}
        _ => return Err(malformed("unknown version or command")),
    }
    let port = |at: usize| {
        payload
            .get(at..at + 2)
            .map(|p| u16::from_be_bytes([p[0], p[1]]))
    };
    let client = match family {
        // TCP over IPv4: two addresses, two ports.
        0x11 => payload
            .get(..4)
            .and_then(|a| <[u8; 4]>::try_from(a).ok())
            .map(|a| IpAddr::from(Ipv4Addr::from(a)))
            .zip(port(8)),
        // TCP over IPv6.
        0x21 => payload
            .get(..16)
            .and_then(|a| <[u8; 16]>::try_from(a).ok())
            .map(|a| IpAddr::from(Ipv6Addr::from(a)))
            .zip(port(32)),
        // Unspecified, or a Unix socket: no address to use.
        _ => return Ok(None),
    };
    client
        .map(|(ip, port)| Some(SocketAddr::new(ip, port)))
        .ok_or_else(|| malformed("bad addresses"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn proxies(header: ForwardedHeader) -> Proxies {
        let proxies = Proxies::default();
        proxies.set_config(&ProxyConfig {
            protocol_from: vec!["10.0.0.0/8".to_owned()],
            headers_from: vec!["127.0.0.1".to_owned(), "10.0.0.0/8".to_owned()],
            header,
        });
        proxies
    }

    fn peer(text: &str) -> SocketAddr {
        text.parse().unwrap()
    }

    /// What `accept` makes of `bytes` from `from`, and what is left to read.
    async fn accept(from: &str, bytes: &[u8]) -> (io::Result<SocketAddr>, Vec<u8>) {
        let mut stream = bytes;
        let got = proxies(ForwardedHeader::default())
            .accept(&mut stream, peer(from))
            .await;
        (got, stream.to_vec())
    }

    #[tokio::test]
    async fn a_proxy_names_the_client_in_version_1() {
        let (client, rest) = accept(
            "10.0.0.1:1",
            b"PROXY TCP4 192.0.2.7 10.0.0.9 5000 6697\r\n\x16\x03",
        )
        .await;
        assert_eq!(client.unwrap(), peer("192.0.2.7:5000"));
        assert_eq!(rest, b"\x16\x03", "read beyond the header");
        let (client, _) = accept("10.0.0.1:1", b"PROXY TCP6 2001:db8::7 ::1 5 6\r\nNICK a").await;
        assert_eq!(client.unwrap(), peer("[2001:db8::7]:5"));
        let (client, _) = accept("10.0.0.1:1", b"PROXY UNKNOWN\r\n").await;
        assert_eq!(client.unwrap(), peer("10.0.0.1:1"));
    }

    #[tokio::test]
    async fn a_proxy_names_the_client_in_version_2() {
        let mut v4 = V2_SIGNATURE.to_vec();
        v4.extend([0x21, 0x11, 0, 15]);
        v4.extend([192, 0, 2, 7, 10, 0, 0, 9, 0x13, 0x88, 0x1a, 0x29]);
        // An extra field, which is skipped.
        v4.extend([0x04, 0, 0]);
        v4.extend(b"rest");
        let (client, rest) = accept("10.0.0.1:1", &v4).await;
        assert_eq!(client.unwrap(), peer("192.0.2.7:5000"));
        assert_eq!(rest, b"rest");

        let mut v6 = V2_SIGNATURE.to_vec();
        v6.extend([0x21, 0x21, 0, 36]);
        v6.extend("2001:db8::7".parse::<Ipv6Addr>().unwrap().octets());
        v6.extend([0u8; 16]);
        v6.extend([0x13, 0x88, 0x1a, 0x29]);
        let (client, _) = accept("10.0.0.1:1", &v6).await;
        assert_eq!(client.unwrap(), peer("[2001:db8::7]:5000"));

        // A health check of the proxy itself.
        let mut local = V2_SIGNATURE.to_vec();
        local.extend([0x20, 0, 0, 0]);
        let (client, _) = accept("10.0.0.1:1", &local).await;
        assert_eq!(client.unwrap(), peer("10.0.0.1:1"));
    }

    #[tokio::test]
    async fn a_proxy_header_is_required_from_a_proxy_and_ignored_from_others() {
        let long = format!("PROXY TCP4 {}\r\n", "1".repeat(200));
        let mut short_v2 = V2_SIGNATURE.to_vec();
        short_v2.extend([0x21, 0x11, 0, 4, 192, 0, 2, 7]);
        for bad in [
            &b"NICK alice\r\nUSER a 0 * :a\r\n"[..],
            b"PROXY TCP4 2001:db8::1 ::1 5 6\r\n",
            b"PROXY TCP4 192.0.2.7\r\n",
            b"PROXY TCP4 192.0.2.7 10.0.0.9 99999 6697\r\n",
            b"PROXY TCP4 192.0",
            long.as_bytes(),
            &short_v2,
        ] {
            assert!(accept("10.0.0.1:1", bad).await.0.is_err(), "{bad:?}");
        }
        // Whoever is no proxy cannot claim an address: the bytes are the
        // client's first line.
        let claim = b"PROXY TCP4 192.0.2.7 10.0.0.9 5000 6697\r\n";
        let (client, rest) = accept("198.51.100.1:1", claim).await;
        assert_eq!(client.unwrap(), peer("198.51.100.1:1"));
        assert_eq!(rest, claim);
    }

    #[test]
    fn forwarded_headers_count_only_from_a_proxy() {
        let proxies = proxies(ForwardedHeader::XForwardedFor);
        let client = |from: &str, values: &[&str]| {
            let headers = values.iter().map(|v| ("x-forwarded-for", *v));
            proxies.client(peer(from), headers).ip().to_string()
        };
        assert_eq!(client("127.0.0.1:1", &["192.0.2.7"]), "192.0.2.7");
        assert_eq!(client("127.0.0.1:1", &["2001:db8::7"]), "2001:db8::7");
        assert_eq!(client("[::ffff:127.0.0.1]:1", &["192.0.2.7"]), "192.0.2.7");
        // The client wrote the first entry itself, the proxy added the last.
        assert_eq!(client("127.0.0.1:1", &["8.8.8.8, 192.0.2.7"]), "192.0.2.7");
        assert_eq!(
            client("127.0.0.1:1", &["8.8.8.8", "192.0.2.7"]),
            "192.0.2.7"
        );
        // Two proxies in a row.
        assert_eq!(
            client("127.0.0.1:1", &["8.8.8.8, 192.0.2.7, 10.1.1.1"]),
            "192.0.2.7"
        );
        assert_eq!(client("198.51.100.1:1", &["192.0.2.7"]), "198.51.100.1");
        assert_eq!(client("127.0.0.1:1", &[]), "127.0.0.1");
        assert_eq!(client("127.0.0.1:1", &["8.8.8.8, unknown"]), "127.0.0.1");
        // The other header is what the client sent, passed on unchanged.
        let other = [("forwarded", "for=8.8.8.8")].into_iter();
        assert_eq!(
            proxies.client(peer("127.0.0.1:1"), other).ip().to_string(),
            "127.0.0.1"
        );
    }

    #[test]
    fn the_standard_forwarded_header_is_read() {
        let proxies = proxies(ForwardedHeader::Forwarded);
        for (value, want) in [
            ("for=192.0.2.7", "192.0.2.7"),
            (
                "proto=https;For=\"192.0.2.7:4711\";by=10.0.0.1",
                "192.0.2.7",
            ),
            ("for=8.8.8.8, for=\"[2001:db8::7]:4711\"", "2001:db8::7"),
            ("for=_hidden", "127.0.0.1"),
        ] {
            let got = proxies.client(peer("127.0.0.1:1"), [("forwarded", value)].into_iter());
            assert_eq!(got.ip().to_string(), want, "{value}");
        }
    }
}
