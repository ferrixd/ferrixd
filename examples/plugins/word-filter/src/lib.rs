//! The smallest useful ferrixd plugin: it blocks channel messages that contain
//! a listed word. No SDK and no dependencies, so everything a plugin needs is
//! in this file: `alloc`, one hook, and three host functions.
//!
//! ```toml
//! [plugins.config.word-filter]
//! words = "casino, lottery"
//! reason = "No advertising, please"    # optional
//! ```

// Natively only the tests use the logic.
#![cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]

/// The host functions this plugin uses. Natively (`cargo test`) there is no
/// host, so the tests below cover the logic only.
#[cfg(target_arch = "wasm32")]
mod host {
    /// Room for one setting; longer ones are not read.
    const SIZE: usize = 8192;
    type Buffer = [u8; SIZE];

    #[repr(i32)]
    enum Size {
        OfBuffer = SIZE as i32,
    }

    // `safe`, so callers need no `unsafe`: no arguments can break the plugin's
    // memory. The server checks every address, and only copies what `ptr` and
    // `len` name. It writes through `out` alone: a reference to all of a
    // buffer, whose size is the only value `Size` has.
    #[link(wasm_import_module = "ferrix")]
    unsafe extern "C" {
        safe fn log_at(level: i32, ptr: *const u8, len: i32);
        safe fn set_reason(ptr: *const u8, len: i32);
        safe fn config_get(kptr: *const u8, klen: i32, out: &mut Buffer, cap: Size) -> i32;
    }

    /// Log at `info` level.
    pub fn info(text: &str) {
        log_at(1, text.as_ptr(), text.len() as i32);
    }

    /// Tell the sender why the message was blocked.
    pub fn reason(text: &str) {
        set_reason(text.as_ptr(), text.len() as i32);
    }

    /// A setting from `[plugins.config.word-filter]` or the manifest.
    pub fn setting(key: &str) -> String {
        let mut buf = Box::new([0; SIZE]);
        let n = config_get(key.as_ptr(), key.len() as i32, &mut buf, Size::OfBuffer);
        // -1: not set. More than the buffer: nothing was written.
        let Ok(n) = usize::try_from(n) else {
            return String::new();
        };
        let Some(value) = buf.get(..n) else {
            let text = format!("word-filter: ignored {key}, longer than {SIZE} bytes");
            log_at(2, text.as_ptr(), text.len() as i32);
            return String::new();
        };
        String::from_utf8_lossy(value).into_owned()
    }
}

/// The first of the comma-separated `words` that `text` contains as a whole
/// word, ignoring case.
fn find<'a>(text: &str, words: &'a str) -> Option<&'a str> {
    let text = text.to_lowercase();
    words
        .split(',')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .find(|word| {
            let word = word.to_lowercase();
            text.split(|c: char| !c.is_alphanumeric())
                .any(|part| part == word)
        })
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    /// The event the server is about to report.
    static EVENT: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The host asks for memory here before each hook and writes the event into
/// it. It never frees anything; here the next event does. One is in use at a time.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: i32) -> i32 {
    let mut buf = vec![0; len.max(0) as usize];
    let ptr = buf.as_mut_ptr() as i32;
    EVENT.set(buf); // moves the vector, not the bytes: `ptr` stays right
    ptr
}

/// Called for every channel message, with its text. Not 0 blocks it. The two
/// parameters are the address and length of what `alloc` returned.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn ferrix_on_message(_ptr: i32, _len: i32) -> i32 {
    let Ok(text) = String::from_utf8(EVENT.take()) else {
        return 0;
    };
    let words = host::setting("words");
    let Some(word) = find(&text, &words) else {
        return 0;
    };
    host::info(&format!("word-filter: blocked a message with {word:?}"));
    host::reason(&host::setting("reason"));
    1
}

#[cfg(test)]
mod tests {
    use super::find;

    #[test]
    fn whole_words_are_found_in_any_case() {
        assert_eq!(
            find("Best CASINO in town!", "lottery, casino"),
            Some("casino")
        );
        assert_eq!(find("occasional", "casino"), None);
        assert_eq!(find("Ärger", "ärger"), Some("ärger"));
    }

    #[test]
    fn an_empty_list_blocks_nothing() {
        assert_eq!(find("anything", ""), None);
        assert_eq!(find("anything ,", " , "), None);
    }
}
