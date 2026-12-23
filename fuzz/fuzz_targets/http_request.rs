#![no_main]
//! Fuzz target for the HTTP server: request heads, bodies, ranges, and the
//! PROXY protocol header a load balancer puts before the connection. The
//! answer to any input is a complete HTTP response, or none.

use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};

use ferrixd::config::{ForwardedHeader, ProxyConfig};
use ferrixd::httpd::{self, BoxFuture, ByteRange, Request, Response, Service};
use ferrixd::proxy::Proxies;
use libfuzzer_sys::fuzz_target;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BODY: u64 = 10_000;

/// Uses everything a request offers.
struct Echo(Proxies);

impl Service for Echo {
    fn body_limit(&self, _method: &str, _path: &str) -> usize {
        1 << 20
    }

    fn proxies(&self) -> Proxies {
        self.0.clone()
    }

    fn handle(self: Arc<Self>, request: Request) -> BoxFuture {
        Box::pin(async move {
            let _ = request.query_param("a");
            let _ = request.cookie("a");
            let _ = httpd::percent_decode(&request.path);
            if request.has_version("\"a\"") {
                return Response::empty(304);
            }
            let (start, len) = match request.byte_range(BODY, "\"a\"") {
                ByteRange::Full => (0, BODY),
                ByteRange::Part { start, len } => (start, len),
                ByteRange::Unsatisfiable => return Response::empty(416),
            };
            assert!(len > 0 && start + len <= BODY, "{start} + {len}");
            let body = vec![b'x'; usize::try_from(len).unwrap()];
            Response::streamed(206, "text/plain", len, Box::new(std::io::Cursor::new(body)))
        })
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    })
}

fuzz_target!(|data: &[u8]| {
    let peer: SocketAddr = "127.0.0.1:1".parse().unwrap();
    let trusted = vec!["127.0.0.1".to_owned()];
    let proxies = Proxies::default();
    proxies.set_config(&ProxyConfig {
        protocol_from: trusted.clone(),
        headers_from: trusted,
        header: if data.len() % 2 == 0 {
            ForwardedHeader::XForwardedFor
        } else {
            ForwardedHeader::Forwarded
        },
    });
    runtime().block_on(async {
        let mut rest = data;
        let _ = proxies.accept(&mut rest, peer).await;

        let (mut client, server) = tokio::io::duplex(1 << 16);
        let served = httpd::connection(server, peer, false, Arc::new(Echo(proxies)));
        let asked = async {
            // It may answer and close before all of it is read.
            let _ = client.write_all(data).await;
            let _ = client.shutdown().await;
            let mut answer = Vec::new();
            let _ = client.read_to_end(&mut answer).await;
            answer
        };
        let ((), answer) = tokio::join!(served, asked);
        assert!(
            answer.is_empty() || answer.starts_with(b"HTTP/1.1 "),
            "{:?}",
            String::from_utf8_lossy(&answer)
        );
    });
});
