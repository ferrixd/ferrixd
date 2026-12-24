#![no_main]
//! Fuzz target for SCRAM-SHA-256: the client's two messages, which anyone
//! can send before logging in, and stored credentials. Without the password
//! no input may log in.

use std::sync::OnceLock;

use ferrixd::scram::{Exchange, ScramCreds, derive, deterministic_salt};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    static CREDS: OnceLock<ScramCreds> = OnceLock::new();
    let creds = CREDS.get_or_init(|| {
        // The same in every run, so that a finding can be reproduced.
        let password = format!("{:?}", deterministic_salt("a password no input has"));
        derive(&password, &deterministic_salt("salt"), 1)
    });
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    if let Some(creds) = ScramCreds::decode(text) {
        let encoded = creds.encode();
        assert_eq!(ScramCreds::decode(&encoded).unwrap().encode(), encoded);
    }
    let (first, last) = text.split_once('\n').unwrap_or((text, ""));
    let lookup = |name: &str| (name != "nobody").then(|| (name.to_owned(), creds.clone()));
    if let Some((exchange, _)) = Exchange::start(first, "servernonce", lookup) {
        // The nonce is new each time; put it where the input leaves room.
        for last in [last.to_owned(), last.replace('$', "servernonce")] {
            assert!(exchange.finish(&last).is_none(), "{last:?} logged in");
        }
    }
});
