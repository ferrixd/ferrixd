#![no_main]
//! Fuzz target for the TS6 frames of a bridge: parsing a line, and writing
//! what it means for the other side.

use std::collections::HashSet;
use std::sync::{Arc, OnceLock};

use ferrix_protocol::{Limits, Message};
use ferrixd::s2s::LinkMessage;
use ferrixd::state::{Server, ServerInfo};
use ferrixd::ts6::{self, UidMapper};
use libfuzzer_sys::fuzz_target;

fn server() -> &'static Arc<Server> {
    static SERVER: OnceLock<Arc<Server>> = OnceLock::new();
    SERVER.get_or_init(|| {
        Server::new(ServerInfo {
            name: "irc.test".into(),
            sid: "1AA".into(),
            network: "Test".into(),
            description: "fuzz".into(),
            icon: None,
            version: "fuzz".into(),
            created: "now".into(),
            casemapping: ferrixd::casemap::CaseMapping::Ascii,
            chantypes: "#&+".into(),
            motd: Vec::new(),
            history_len: 10,
            history_max_targets: 10,
            max_channels: 10,
            cloak_key: None,
            sts: None,
        })
    })
}

fuzz_target!(|data: &[u8]| {
    let Ok(message) = Message::parse_with(data, &Limits::default()) else {
        return;
    };
    let frame = ts6::parse_ts6(&message);
    let _ = frame.names_local_channel();
    // The same line as a frame of the native protocol, on its way to TS6.
    if let Some(frame) = LinkMessage::from_message(&message) {
        let caps: HashSet<String> = ["EUID", "BAN", "MLOCK", "SAVE", "SERVICES"]
            .map(str::to_owned)
            .into();
        for line in ts6::encode_outbound(&frame, server(), &mut UidMapper::default(), &caps) {
            let body = line.strip_suffix(b"\r\n").unwrap_or(&line);
            assert!(
                !body.contains(&b'\n') && !body.contains(&b'\r'),
                "a line break got into {:?}",
                String::from_utf8_lossy(&line)
            );
        }
    }
});
