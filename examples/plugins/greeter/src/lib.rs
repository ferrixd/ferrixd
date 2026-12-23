//! An example ferrixd plugin that acts and remembers: it sends a notice to
//! people who join one of the configured channels for the first time.
//!
//! It shows a JSON event, an action that needs a grant (`send_notice`), and
//! the key-value store, which survives restarts when `[plugins] state_dir` is
//! set.
//!
//! ```toml
//! [plugins.grants]
//! greeter = ["send_notice"]
//!
//! [plugins.config.greeter]
//! channels = "#lobby, #help"
//! message = "Welcome to {channel}, {nick}! The rules are in the topic."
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
        fn config_get(kptr: *const u8, klen: i32, out: *mut u8, cap: i32) -> i32;
        fn kv_get(kptr: *const u8, klen: i32, out: *mut u8, cap: i32) -> i32;
        fn kv_set(kptr: *const u8, klen: i32, vptr: *const u8, vlen: i32) -> i32;
        fn send_notice(tptr: *const u8, tlen: i32, ptr: *const u8, len: i32) -> i32;
    }

    /// Log at `warn` level.
    pub fn warn(text: &str) {
        // SAFETY: a valid buffer for the duration of the call.
        unsafe { log_at(2, text.as_ptr(), text.len() as i32) };
    }

    type Query = unsafe extern "C" fn(*const u8, i32, *mut u8, i32) -> i32;

    /// `config_get` and `kv_get` share one contract: the length is returned,
    /// the value is written when it fits, and -1 means there is none.
    fn query(ask: Query, key: &str) -> Option<String> {
        // Larger than the largest value the store accepts (8192 bytes).
        let mut buf = vec![0u8; 8192];
        // SAFETY: key and buffer are valid; the host writes at most `cap`.
        let n = unsafe {
            ask(
                key.as_ptr(),
                key.len() as i32,
                buf.as_mut_ptr(),
                buf.len() as i32,
            )
        };
        let n = usize::try_from(n).ok().filter(|n| *n <= buf.len())?;
        buf.truncate(n);
        String::from_utf8(buf).ok()
    }

    /// A setting from `[plugins.config.greeter]` or the manifest.
    pub fn setting(key: &str) -> String {
        query(config_get, key).unwrap_or_default()
    }

    /// A stored value.
    pub fn load(key: &str) -> String {
        query(kv_get, key).unwrap_or_default()
    }

    /// Store a value; `false` if the store is full.
    pub fn store(key: &str, value: &str) -> bool {
        // SAFETY: valid buffers for the duration of the call.
        unsafe {
            kv_set(
                key.as_ptr(),
                key.len() as i32,
                value.as_ptr(),
                value.len() as i32,
            ) == 0
        }
    }

    /// Queue a notice; `false` if the server refused it.
    pub fn notice(nick: &str, text: &str) -> bool {
        // SAFETY: valid buffers for the duration of the call.
        unsafe {
            send_notice(
                nick.as_ptr(),
                nick.len() as i32,
                text.as_ptr(),
                text.len() as i32,
            ) == 0
        }
    }
}

/// The store holds one value of up to 8192 bytes for everyone greeted.
const MAX_SEEN_BYTES: usize = 8000;

/// Whether `channel` is in the comma-separated list `channels`.
fn listed(channel: &str, channels: &str) -> bool {
    channels
        .split(',')
        .any(|c| !c.trim().is_empty() && c.trim().to_lowercase() == channel.to_lowercase())
}

/// The list of who was greeted, with `nick` in `channel` added, or `None` if
/// they are on it already. The oldest entries make room for new ones.
fn remember(seen: &str, nick: &str, channel: &str) -> Option<String> {
    let entry = format!("{} {}", channel.to_lowercase(), nick.to_lowercase());
    if seen.lines().any(|line| line == entry) {
        return None;
    }
    let mut seen = format!("{seen}{entry}\n");
    while seen.len() > MAX_SEEN_BYTES {
        let end = seen.find('\n').map_or(seen.len(), |i| i + 1);
        seen.drain(..end);
    }
    Some(seen)
}

/// Fill in the placeholders of the configured message.
fn greeting(message: &str, nick: &str, channel: &str) -> String {
    message
        .replace("{channel}", channel)
        .replace("{nick}", nick)
}

#[cfg(target_arch = "wasm32")]
mod plugin {
    use std::cell::RefCell;

    use super::{greeting, host, listed, remember};

    thread_local! {
        static PAYLOAD: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    /// The host writes event payloads into memory it obtains from here. It
    /// never frees them, and only one is in use at a time, so one buffer
    /// serves all.
    #[unsafe(no_mangle)]
    pub extern "C" fn alloc(len: i32) -> i32 {
        PAYLOAD.with(|buf| {
            let mut buf = buf.borrow_mut();
            buf.clear();
            buf.reserve(len.max(0) as usize);
            buf.as_mut_ptr() as i32
        })
    }

    /// Someone is joining a channel: `{"nick":"…","channel":"…"}`.
    #[unsafe(no_mangle)]
    pub extern "C" fn ferrix_on_join(ptr: i32, len: i32) -> i32 {
        // SAFETY: the host wrote `len` bytes at `ptr`, which `alloc` returned.
        let bytes = unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize) };
        let Ok(event) = serde_json::from_slice::<serde_json::Value>(bytes) else {
            return 0;
        };
        let (Some(nick), Some(channel)) = (event["nick"].as_str(), event["channel"].as_str())
        else {
            return 0;
        };
        if !listed(channel, &host::setting("channels")) {
            return 0;
        }
        if let Some(seen) = remember(&host::load("seen"), nick, channel) {
            if !host::notice(nick, &greeting(&host::setting("message"), nick, channel)) {
                host::warn("greeter: the server refused the notice (is send_notice granted?)");
            } else if !host::store("seen", &seen) {
                host::warn("greeter: could not store who was greeted");
            }
        }
        0 // never keep anyone out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_are_compared_without_case() {
        assert!(listed("#Lobby", "#help, #lobby"));
        assert!(!listed("#lobby2", "#help, #lobby"));
        assert!(!listed("#lobby", ""));
    }

    #[test]
    fn everyone_is_greeted_once_per_channel() {
        let seen = remember("", "Ann", "#lobby").unwrap();
        assert_eq!(remember(&seen, "ann", "#LOBBY"), None);
        assert!(remember(&seen, "ann", "#help").is_some());
        assert!(remember(&seen, "an", "#lobby").is_some());
    }

    #[test]
    fn the_oldest_entries_make_room() {
        let mut seen = String::new();
        for i in 0..2000 {
            seen = remember(&seen, &format!("nick{i}"), "#lobby").unwrap();
            assert!(seen.len() <= MAX_SEEN_BYTES);
        }
        assert_eq!(remember(&seen, "nick1999", "#lobby"), None);
        assert!(remember(&seen, "nick0", "#lobby").is_some());
    }

    #[test]
    fn placeholders_are_filled_in() {
        assert_eq!(
            greeting("{nick}: {channel}", "ann", "#lobby"),
            "ann: #lobby"
        );
    }
}
