//! Building outbound protocol lines.
//!
//! Handlers construct owned lines here rather than borrowed [`ferrix_protocol`]
//! `Message`s: the server owns the data it emits, and on channel broadcast a
//! line is serialized **once** into [`Bytes`] whose reference-counted handle is
//! cloned to every recipient.
//!
//! Spacing convention: the source prefix (if any) already ends with a space,
//! [`Line::command`]/[`Line::code`] never add a leading space, and every
//! [`Line::param`]/[`Line::trailing`] prepends one.

use std::fmt::Write as _;

use bytes::Bytes;

/// A partially-built protocol line.
#[derive(Debug, Clone)]
pub struct Line {
    buf: String,
}

impl Line {
    /// Start a line with a server source prefix: `:server `.
    #[must_use]
    pub fn server(server: &str) -> Self {
        let mut buf = String::with_capacity(64);
        buf.push(':');
        buf.push_str(server);
        buf.push(' ');
        Self { buf }
    }

    /// Start a line with a user source prefix: `:nick!user@host `.
    #[must_use]
    pub fn user(nick: &str, user: &str, host: &str) -> Self {
        let mut buf = String::with_capacity(64);
        buf.push(':');
        buf.push_str(nick);
        buf.push('!');
        buf.push_str(user);
        buf.push('@');
        buf.push_str(host);
        buf.push(' ');
        Self { buf }
    }

    /// Start a line with no source prefix.
    #[must_use]
    pub fn bare() -> Self {
        Self {
            buf: String::with_capacity(32),
        }
    }

    /// Append the command verb (first token, no leading space).
    #[must_use]
    pub fn command(mut self, command: &str) -> Self {
        self.buf.push_str(command);
        self
    }

    /// Append a 3-digit numeric reply code (first token, no leading space).
    #[must_use]
    pub fn code(mut self, code: u16) -> Self {
        let _ = write!(self.buf, "{code:03}");
        self
    }

    /// Append a middle parameter (prefixed with a space). One that cannot be
    /// a middle parameter would shift everything after it, so it is cut at
    /// the first space, loses a leading colon, and is `*` if nothing is left.
    #[must_use]
    pub fn param(mut self, param: &str) -> Self {
        self.buf.push(' ');
        let word = param.split([' ', '\r', '\n', '\0']).next().unwrap_or("");
        match word.strip_prefix(':') {
            // An IPv6 address: `::1` is `0::1`.
            Some(rest) if rest.starts_with(':') && rest.len() > 1 => {
                self.buf.push('0');
                self.buf.push_str(word);
            }
            Some(_) => self.push_or_star(word.trim_start_matches(':')),
            None => self.push_or_star(word),
        }
        self
    }

    fn push_or_star(&mut self, word: &str) {
        self.buf.push_str(if word.is_empty() { "*" } else { word });
    }

    /// Cut the line, at a character boundary, so that it takes at most 512
    /// bytes with its CRLF: what a client has to read. Only for a line that
    /// ends in free text, before any tags are added.
    #[must_use]
    pub fn fit(mut self) -> Self {
        let max = crate::cap::MAX_LINE - 2;
        if self.buf.len() > max {
            self.buf.truncate(self.buf.floor_char_boundary(max));
        }
        self
    }

    /// Append the trailing parameter (` :...`), which may contain spaces.
    #[must_use]
    pub fn trailing(mut self, trailing: &str) -> Self {
        self.buf.push_str(" :");
        self.buf.push_str(trailing);
        self
    }

    /// Finish the line (appending CRLF) and freeze it into [`Bytes`].
    #[must_use]
    pub fn build(mut self) -> Bytes {
        self.buf.push_str("\r\n");
        Bytes::from(self.buf)
    }

    /// The accumulated line body **without** a trailing CRLF or leading tags —
    /// used as the fixed part of a per-recipient tagged [`crate::deliver::Event`].
    #[must_use]
    pub fn body(self) -> String {
        self.buf
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn numeric_line() {
        let b = Line::server("irc.test")
            .code(1)
            .param("nick")
            .trailing("Welcome to the network")
            .build();
        assert_eq!(&b[..], b":irc.test 001 nick :Welcome to the network\r\n");
    }

    #[test]
    fn user_sourced_privmsg() {
        let b = Line::user("alice", "~a", "host")
            .command("PRIVMSG")
            .param("#chan")
            .trailing("hello world")
            .build();
        assert_eq!(&b[..], b":alice!~a@host PRIVMSG #chan :hello world\r\n");
    }

    #[test]
    fn a_middle_parameter_stays_one() {
        for (param, sent) in [
            ("a b", "a"),
            ("", "*"),
            (" x", "*"),
            (":x", "x"),
            (":", "*"),
            ("::", "*"),
            ("::1", "0::1"),
            ("a:b", "a:b"),
        ] {
            let line = Line::bare().command("X").param(param).param("end").body();
            assert_eq!(line, format!("X {sent} end"), "{param:?}");
        }
    }

    #[test]
    fn a_line_is_cut_between_characters() {
        let line = Line::bare()
            .command("TOPIC")
            .trailing(&"ä".repeat(400))
            .fit();
        let bytes = line.build();
        assert!((510..=512).contains(&bytes.len()), "{}", bytes.len());
        assert!(std::str::from_utf8(&bytes).unwrap().ends_with("ä\r\n"));
    }

    #[test]
    fn bare_command() {
        let b = Line::bare().command("PONG").param("irc.test").build();
        assert_eq!(&b[..], b"PONG irc.test\r\n");
    }
}
