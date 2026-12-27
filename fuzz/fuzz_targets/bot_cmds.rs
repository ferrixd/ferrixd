#![no_main]
//! Fuzz target for the commands and the steps of bots: what a plugin gives, the
//! calls and signals of clients, and the parts of a batch from a linked server.

use ferrixd::botcmds::{Call, List, MAX_PARTS, Part};
use ferrixd::bottools::{People, Report, Signal, Workflows, is_all, is_in, strip};
use libfuzzer_sys::fuzz_target;

/// Every nick is somebody's, whose ID is the nick.
struct Everybody;

impl People for Everybody {
    fn id_of(&self, target: &str) -> Result<Option<String>, &'static str> {
        Ok((!target.starts_with('#')).then(|| target.to_owned()))
    }

    fn nick_of(&self, uid: &str) -> Option<String> {
        Some(uid.to_owned())
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Ok(list) = List::parse(text) {
        assert!(list.pieces().len() <= MAX_PARTS);
    }
    let _ = Call::decode(text);
    let _ = Signal::decode(text);
    // Each line is a report about the work of one bot.
    let mut workflows = Workflows::default();
    for report in text.lines().filter_map(|line| Report::parse(line).ok()) {
        let _ = workflows.report(&report, &Everybody, || "W".to_owned());
    }
    let rest = strip(text);
    assert!(!is_in(&rest));
    assert!(!is_all(text) || !rest.contains('=') || rest.contains("+draft/persist"));
    if let (Some(part), rest) = Part::unmark(text) {
        assert!(part.count <= MAX_PARTS && part.index < part.count);
        assert_eq!(Part::unmark(&part.mark(rest)), (Some(part), rest));
    }
});
