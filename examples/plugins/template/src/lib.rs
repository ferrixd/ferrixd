//! A ferrixd plugin. As it is, it answers `!ping` in a channel; replace that
//! with your own idea.
//!
//! Which hooks and host functions there are:
//! <https://ferrixd.github.io/ferrixd/reference/plugin-abi>

use ferrixd_plugin::{self as fx, Level, Verdict};

// Runs once, when the server loads the plugin.
fx::hook!(ferrix_on_load, |ev| {
    let api = ev.get("api").as_i64().unwrap_or(0);
    fx::log_at(Level::Info, &format!("my-plugin loaded, server ABI {api}"));
});

// Runs for every channel message.
fx::hook!(ferrix_on_message_v2, |ev| {
    if let Some(answer) = answer(ev.str("text"), &fx::config_or("answer", "pong")) {
        fx::send_message(ev.str("target"), &answer);
    }
    Verdict::Allow // Verdict::Block would keep the message from being sent
});

/// What to say to `text`. A function without host calls is easy to test.
fn answer(text: &str, word: &str) -> Option<String> {
    let rest = text.strip_prefix("!ping")?;
    if !rest.is_empty() && !rest.starts_with(' ') {
        return None; // "!pingpong" is something else
    }
    Some(format!("{word}{rest}"))
}

#[cfg(test)]
mod tests {
    use super::answer;

    #[test]
    fn answers_ping_only() {
        assert_eq!(answer("!ping", "pong").as_deref(), Some("pong"));
        assert_eq!(answer("!ping 1", "pong").as_deref(), Some("pong 1"));
        assert_eq!(answer("!pingpong", "pong"), None);
        assert_eq!(answer("hello", "pong"), None);
    }
}
