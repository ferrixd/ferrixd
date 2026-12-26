#![no_main]
//! Fuzz target for the commands of bots: the list a plugin gives, the calls of
//! clients, and the parts of a batch from a linked server.

use ferrixd::botcmds::{Call, List, MAX_PARTS, Part};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(list) = List::parse(text) {
        assert!(list.pieces().len() <= MAX_PARTS);
    }
    let _ = Call::decode(text);
    if let (Some(part), rest) = Part::unmark(text) {
        assert!(part.count <= MAX_PARTS && part.index < part.count);
        assert_eq!(Part::unmark(&part.mark(rest)), (Some(part), rest));
    }
});
