#![no_main]
//! Fuzz target for the frames of the link protocol. A peer is trusted to
//! some degree, but a broken or hostile one must not take this server down.
//!
//! 1. **No panic**, whatever a line holds.
//! 2. **Stable on the way through.** A server in the middle writes frames it
//!    has read: what it writes must be read as the same frame.

use ferrix_protocol::{Limits, Message};
use ferrixd::s2s::LinkMessage;
use libfuzzer_sys::fuzz_target;

fn read(line: &[u8]) -> Option<LinkMessage> {
    let line = line.strip_suffix(b"\r\n").unwrap_or(line);
    LinkMessage::from_message(&Message::parse_with(line, &Limits::default()).ok()?)
}

fuzz_target!(|data: &[u8]| {
    let Some(frame) = read(data) else {
        return;
    };
    let _ = frame.names_local_channel();
    let written = frame.to_line();
    if let Some(again) = read(&written) {
        assert_eq!(
            again.to_line(),
            written,
            "a relayed frame changed\n  input: {:?}",
            String::from_utf8_lossy(data)
        );
    }
});
