#![no_main]
//! Fuzz target for link previews: the message a link is looked for in, and
//! the page behind it. What comes out fits the tags it is sent in.

use ferrixd::preview;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let text = String::from_utf8_lossy(data);
    if let Some(link) = preview::first_link(&text) {
        assert!(link.starts_with("https://") && link.len() <= 2048);
        assert!(link.bytes().all(|b| b.is_ascii_graphic()) && !link.contains('#'));
        assert_eq!(preview::first_link(&link).as_deref(), Some(link.as_str()));
    }
    let page = preview::read_page(&text);
    for shown in [&page.title, &page.description].into_iter().flatten() {
        assert!(!shown.is_empty() && shown.len() <= 500);
        assert!(!shown.chars().any(char::is_control));
    }
});
