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
    #[link(wasm_import_module = "ferrix")]
    unsafe extern "C" {
        fn log_at(level: i32, ptr: *const u8, len: i32);
        fn set_reason(ptr: *const u8, len: i32);
        fn config_get(kptr: *const u8, klen: i32, out: *mut u8, cap: i32) -> i32;
    }

    /// Log at `info` level.
    pub fn info(text: &str) {
        // SAFETY: a valid buffer for the duration of the call.
        unsafe { log_at(1, text.as_ptr(), text.len() as i32) };
    }

    /// Tell the sender why the message was blocked.
    pub fn reason(text: &str) {
        // SAFETY: as above.
        unsafe { set_reason(text.as_ptr(), text.len() as i32) };
    }

    /// A setting from `[plugins.config.word-filter]` or the manifest.
    pub fn setting(key: &str) -> String {
        let mut buf = vec![0u8; 1024];
        loop {
            // SAFETY: key and buffer are valid; the host writes at most `cap`.
            let n = unsafe {
                config_get(
                    key.as_ptr(),
                    key.len() as i32,
                    buf.as_mut_ptr(),
                    buf.len() as i32,
                )
            };
            // -1: not set. More than the buffer: nothing was written, retry.
            let Ok(n) = usize::try_from(n) else {
                return String::new();
            };
            if n <= buf.len() {
                buf.truncate(n);
                return String::from_utf8(buf).unwrap_or_default();
            }
            buf.resize(n, 0);
        }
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

/// The host asks for memory here before each hook and writes the event into
/// it. It never frees anything, and only one event is in use at a time, so one
/// fixed buffer is enough. An event that does not fit gets an address outside
/// the memory: the host then skips this plugin for that event.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn alloc(len: i32) -> i32 {
    const CAP: usize = 16 * 1024;
    static mut BUF: [u8; CAP] = [0; CAP];
    if usize::try_from(len).is_ok_and(|len| len <= CAP) {
        (&raw mut BUF) as i32
    } else {
        -1
    }
}

/// Called for every channel message, with its text. Not 0 blocks it.
#[cfg(target_arch = "wasm32")]
#[unsafe(no_mangle)]
pub extern "C" fn ferrix_on_message(ptr: i32, len: i32) -> i32 {
    // SAFETY: the host wrote `len` bytes at `ptr`, which `alloc` returned.
    let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return 0;
    };
    let words = host::setting("words");
    let Some(word) = find(text, &words) else {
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
