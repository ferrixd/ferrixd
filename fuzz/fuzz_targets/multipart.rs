#![no_main]
//! Fuzz target for the forms Obby uploads files in. The boundary comes from
//! the first line. Whatever the input, a file that is found is a piece of it.

use ferrixd::multipart;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut halves = data.splitn(2, |b| *b == b'\n');
    let content_type = String::from_utf8_lossy(halves.next().unwrap_or_default()).into_owned();
    let body = halves.next().unwrap_or_default();
    for content_type in [content_type.as_str(), "multipart/form-data; boundary=x"] {
        if let Some(file) = multipart::file(content_type, body.to_vec()) {
            assert!(file.data.is_empty() || body.windows(file.data.len()).any(|w| w == file.data));
        }
    }
});
