//! The commands a client can use, as `obsidianirc/cmdslist` lists them.
//!
//! [`COMMANDS`] is the one list of the commands the dispatcher knows (see
//! [`crate::command::dispatch`]), with what each one needs. A client with the
//! capability gets the names it can use when it is registered, and the
//! changes whenever an operator status, the configuration or a runtime
//! setting changes them.

use std::sync::Arc;

use bytes::Bytes;

use crate::cap::{Cap, MAX_LINE};
use crate::config::VerificationMode;
use crate::oper::Privilege;
use crate::session::prepend_tag;
use crate::state::{ClientEntry, Server};
use crate::wire::Line;

/// What a command needs to be of use to a registered client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Needs {
    /// Nothing.
    Always,
    /// It only works while connecting, or is switched off for good.
    Never,
    /// The feature behind a capability the server offers only sometimes.
    Cap(Cap),
    /// An operator with this privilege.
    Oper(Privilege),
    /// Open self-registration.
    Registration,
    /// E-mail addresses that are confirmed.
    Verification,
    /// `[reporting.listing]`.
    Listing,
    /// `[filehost]`.
    Uploads,
}
use Needs::{Always, Cap as Feature, Listing, Never, Oper, Registration, Uploads, Verification};

/// Every command, sorted by name.
static COMMANDS: &[(&str, Needs)] = &[
    ("ACCOUNT", Always),
    ("ADMIN", Always),
    ("AUTHENTICATE", Always),
    ("AWAY", Always),
    ("BATCH", Always),
    ("CALL", Feature(Cap::Calls)),
    ("CAP", Always),
    ("CHANNEL", Always),
    ("CHATHISTORY", Always),
    ("CHGHOST", Oper(Privilege::Chghost)),
    ("CONNECT", Oper(Privilege::Link)),
    ("DIE", Oper(Privilege::Die)),
    ("DLINE", Oper(Privilege::Dline)),
    ("GLINE", Oper(Privilege::Gline)),
    ("GLOBOPS", Oper(Privilege::Wallops)),
    ("HELP", Always),
    ("HELPOP", Always),
    ("INFO", Always),
    ("INVITE", Always),
    ("ISON", Always),
    ("ISUPPORT", Always),
    ("JOIN", Always),
    ("KEYS", Feature(Cap::E2ee)),
    ("KICK", Always),
    ("KILL", Oper(Privilege::Kill)),
    ("KLINE", Oper(Privilege::Kline)),
    ("KNOCK", Always),
    ("LINKS", Always),
    ("LIST", Always),
    ("LISTING", Listing),
    ("LUSERS", Always),
    ("MAP", Always),
    ("MARKREAD", Always),
    ("METADATA", Always),
    ("MODE", Always),
    ("MONITOR", Always),
    ("MOTD", Always),
    ("NAMES", Always),
    ("NICK", Always),
    ("NOTICE", Always),
    ("OPER", Always),
    ("OPERWALL", Oper(Privilege::Wallops)),
    ("PART", Always),
    ("PASS", Never),
    ("PING", Always),
    ("PONG", Always),
    ("PRIVMSG", Always),
    ("PROP", Always),
    ("QUIT", Always),
    ("REDACT", Always),
    ("REGISTER", Registration),
    ("REHASH", Oper(Privilege::Rehash)),
    ("RENAME", Always),
    ("RESTART", Oper(Privilege::Die)),
    ("SAJOIN", Oper(Privilege::Override)),
    ("SAMODE", Oper(Privilege::Override)),
    ("SEARCH", Feature(Cap::Search)),
    ("SERVICE", Never),
    ("SERVLIST", Always),
    ("SETNAME", Always),
    ("SILENCE", Always),
    ("SQUERY", Always),
    ("SQUIT", Oper(Privilege::Link)),
    ("STATS", Always),
    ("SUMMON", Never),
    ("TAGMSG", Always),
    ("TIME", Always),
    ("TOKEN", Uploads),
    ("TOPIC", Always),
    ("TRACE", Always),
    ("UNDLINE", Oper(Privilege::Dline)),
    ("UNGLINE", Oper(Privilege::Gline)),
    ("UNKLINE", Oper(Privilege::Kline)),
    ("UNREGISTER", Always),
    ("USER", Never),
    ("USERHOST", Always),
    ("USERS", Never),
    ("VERIFY", Verification),
    ("VERSION", Always),
    ("WALLOPS", Oper(Privilege::Wallops)),
    ("WATCH", Always),
    ("WEBIRC", Never),
    ("WEBPUSH", Feature(Cap::WebPush)),
    ("WHO", Always),
    ("WHOIS", Always),
    ("WHOWAS", Always),
];

/// The set of commands one connection was told about: a bit per entry of
/// [`COMMANDS`].
type Set = u128;
const _: () = assert!(COMMANDS.len() <= Set::BITS as usize);

/// The command called `upper` (in upper case) as a `&'static str`.
#[must_use]
pub fn known(upper: &str) -> Option<&'static str> {
    let at = COMMANDS.binary_search_by(|(name, _)| (*name).cmp(upper));
    at.ok().map(|i| COMMANDS[i].0)
}

impl Server {
    /// The commands `user` can use now.
    fn usable_commands(&self, user: &ClientEntry) -> Set {
        let service = user.data.lock().service;
        let usable = |name: &str, needs: Needs| {
            if service && !crate::command::rfc2812::service_may_use(name) {
                return false;
            }
            match needs {
                Always => true,
                Never => false,
                Feature(cap) => self.cap_available(cap),
                Oper(privilege) => self.client_may(user, privilege),
                Registration => self.registration_open(),
                Verification => self.registration.config().verification != VerificationMode::None,
                Listing => self.reporting.config().listing.enabled,
                Uploads => self.filehost.get().is_some(),
            }
        };
        COMMANDS
            .iter()
            .enumerate()
            .filter(|(_, (name, needs))| usable(name, *needs))
            .fold(0, |set, (i, _)| set | (1 << i))
    }

    /// Tell the connections of `user` which commands it can use: all of
    /// them to one that was not told yet, else what changed since. Call it
    /// when they are past the welcome.
    pub fn sync_commands(&self, user: &Arc<ClientEntry>) {
        for conn in user.connections() {
            self.sync_commands_of(user, &conn, true);
        }
    }

    /// The same for everybody, after a change of the configuration. (A
    /// connection that is still registering gets its first list later.)
    pub fn sync_all_commands(&self) {
        for user in self.clients_snapshot() {
            for conn in user.connections() {
                self.sync_commands_of(&user, &conn, false);
            }
        }
    }

    fn sync_commands_of(&self, user: &ClientEntry, conn: &ClientEntry, first: bool) {
        // Held until the lines are queued: two changes at once go out in the
        // order they were compared in.
        let mut told = conn.commands_told.lock();
        let caps = conn.own_caps();
        if !caps.has(Cap::CmdsList) || !caps.has(Cap::Batch) {
            *told = None;
            return;
        }
        if told.is_none() && !first {
            return;
        }
        let before = told.unwrap_or(0);
        let now = self.usable_commands(user);
        *told = Some(now);
        if before == now {
            return;
        }
        let changes: Vec<String> = COMMANDS
            .iter()
            .enumerate()
            .filter(|(i, _)| (before ^ now) >> i & 1 != 0)
            .map(|(i, (name, _))| {
                let sign = if now >> i & 1 == 1 { '+' } else { '-' };
                format!("{sign}{}", name.to_ascii_lowercase())
            })
            .collect();
        for line in batch(&self.info.name, &self.history.next_msgid(), &changes) {
            conn.send_direct(line);
        }
    }
}

/// Most parameters of a message (RFC 2812); a client may drop more.
const MAX_PARAMS: usize = 15;

/// `changes` as an `obsidianirc/cmdslist` batch of lines that fit
/// [`MAX_LINE`], tags included, and have at most [`MAX_PARAMS`] names.
fn batch(server: &str, reference: &str, changes: &[String]) -> Vec<Bytes> {
    let frame = |sign: char| {
        Line::server(server)
            .command("BATCH")
            .param(&format!("{sign}{reference}"))
    };
    let empty = format!("@batch={reference} :{server} CMDSLIST\r\n").len();
    let mut lines = vec![frame('+').param(Cap::CmdsList.name()).build()];
    let mut rest = changes;
    while !rest.is_empty() {
        let mut len = empty;
        let fit = rest
            .iter()
            .take(MAX_PARAMS)
            .take_while(|change| {
                len += 1 + change.len();
                len <= MAX_LINE
            })
            .count()
            .max(1);
        let (now, later) = rest.split_at(fit);
        rest = later;
        let line = now
            .iter()
            .fold(Line::server(server).command("CMDSLIST"), |line, change| {
                line.param(change)
            });
        lines.push(prepend_tag(&line.build(), &format!("batch={reference}")));
    }
    lines.push(frame('-').build());
    lines
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn every_command_of_the_dispatcher_is_listed() {
        let source = include_str!("command.rs");
        let start = source.find("pub fn dispatch(").unwrap();
        let end = start + source[start..].find("\n}\n").unwrap();
        // The arms are `Some("JOIN") => …` and `Some("HELP" | "HELPOP")`;
        // WEBIRC is compared before them.
        let dispatched: BTreeSet<&str> = source[start..end]
            .split("Some(\"")
            .skip(1)
            .filter_map(|rest| rest.split_once(')'))
            .flat_map(|(names, _)| names.split('|').map(|name| name.trim_matches(['"', ' '])))
            .filter(|name| !name.is_empty() && name.bytes().all(|b| b.is_ascii_uppercase()))
            .collect();
        let listed: BTreeSet<&str> = COMMANDS.iter().map(|(name, _)| *name).collect();
        assert!(
            dispatched.len() > 80,
            "the arms were not found: {dispatched:?}"
        );
        assert_eq!(dispatched, listed);
    }

    #[test]
    fn the_table_is_sorted() {
        assert!(COMMANDS.is_sorted_by(|a, b| a.0 < b.0));
        assert_eq!(known("PRIVMSG"), Some("PRIVMSG"));
        assert_eq!(known("NOSUCH"), None);
    }

    #[test]
    fn long_lists_are_split() {
        let changes: Vec<String> = (0..200).map(|i| format!("+command{i}")).collect();
        // (Bytes count, not characters.)
        for server in ["irc.example.org", &"ü".repeat(100)] {
            check_lines(server, &changes);
        }
    }

    fn check_lines(server: &str, changes: &[String]) {
        let lines = batch(server, "0123456789abcdef", changes);
        assert!(lines.len() > 4);
        let count = |line: &Bytes| line.split(|b| *b == b' ').count();
        assert!(lines.iter().all(|l| count(l) <= 3 + MAX_PARAMS));
        let mut names = Vec::new();
        for line in &lines {
            assert!(line.len() <= MAX_LINE, "{} bytes", line.len());
            let text = std::str::from_utf8(line).unwrap().trim_end();
            if let Some((_, list)) = text.split_once(" CMDSLIST ") {
                names.extend(list.split(' ').map(str::to_owned));
            }
        }
        assert_eq!(names, changes);
    }
}
