#![no_main]
//! Fuzz target for the WebSocket transport: the upgrade request, and the
//! frames after it. Every line it hands on is one line within the limit.

use std::sync::OnceLock;

use libfuzzer_sys::fuzz_target;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_LINE: usize = 8191 + 512;
const UPGRADE: &[u8] = b"GET /irc HTTP/1.1\r\nHost: a\r\nUpgrade: websocket\r\n\
    Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
    Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: text.ircv3.net\r\n\r\n";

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
    // The first byte chooses: an upgrade request, or frames after a good one.
    let Some((&first, data)) = data.split_first() else {
        return;
    };
    let head = if first % 4 == 0 { &b""[..] } else { UPGRADE };
    runtime().block_on(async {
        let (mut client, server) = tokio::io::duplex(1 << 16);
        let served = async {
            let Ok(mut ws) = ferrixd::websocket::accept(server, MAX_LINE).await else {
                return;
            };
            let mut lines = Vec::new();
            let _ = ws.read_to_end(&mut lines).await;
            for line in lines.split_inclusive(|b| *b == b'\n') {
                assert!(line.len() <= MAX_LINE + 2, "a line of {} bytes", line.len());
            }
        };
        let sent = async {
            let _ = client.write_all(head).await;
            let _ = client.write_all(data).await;
            let _ = client.shutdown().await;
            let _ = client.read_to_end(&mut Vec::new()).await;
        };
        tokio::join!(served, sent);
    });
});
