//! What an IRC operator may do, and what they are told.
//!
//! A `[[operators]]` entry holds every [`Privilege`], unless it names a class
//! (`[[operator_classes]]`), which lists the ones it has. The check happens
//! when a command runs, against the configuration as it is then, so a
//! `REHASH` that takes a privilege away applies to operators already logged
//! in.
//!
//! [`Watch`]s are the kinds of server notices an operator can subscribe to
//! with `MODE <nick> +s`.

use crate::state::Server;
use crate::wire::Line;

/// One thing an operator may be allowed to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Privilege {
    /// `KILL`.
    Kill,
    /// `KLINE`, `UNKLINE`.
    Kline,
    /// `GLINE`, `UNGLINE`.
    Gline,
    /// `DLINE`, `UNDLINE`.
    Dline,
    /// `CHGHOST`.
    Chghost,
    /// `WALLOPS`, `GLOBOPS`, and announcements from the dashboard.
    Wallops,
    /// `REHASH`, certificates, log level and runtime settings.
    Rehash,
    /// `DIE`, `RESTART`.
    Die,
    /// `CONNECT`, `SQUIT`.
    Link,
    /// Changing other people's accounts and channel registrations.
    Accounts,
    /// Joining past bans and `+i`, `SAMODE`, `SAJOIN`.
    Override,
    /// Real addresses, hidden channels and users, `STATS` on bans and
    /// operators, server notices.
    Inspect,
    /// Logging in to the dashboard.
    Dashboard,
}

impl Privilege {
    /// All of them, in the order of the documentation.
    pub const ALL: [Self; 13] = [
        Self::Kill,
        Self::Kline,
        Self::Gline,
        Self::Dline,
        Self::Chghost,
        Self::Wallops,
        Self::Rehash,
        Self::Die,
        Self::Link,
        Self::Accounts,
        Self::Override,
        Self::Inspect,
        Self::Dashboard,
    ];

    /// The name in the configuration and in `ERR_NOPRIVS`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kill => "kill",
            Self::Kline => "kline",
            Self::Gline => "gline",
            Self::Dline => "dline",
            Self::Chghost => "chghost",
            Self::Wallops => "wallops",
            Self::Rehash => "rehash",
            Self::Die => "die",
            Self::Link => "link",
            Self::Accounts => "accounts",
            Self::Override => "override",
            Self::Inspect => "inspect",
            Self::Dashboard => "dashboard",
        }
    }

    /// The privilege called `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.as_str() == name)
    }
}

/// A set of privileges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Privileges(u32);

impl Privileges {
    /// Every privilege: an operator without a class.
    #[must_use]
    pub fn all() -> Self {
        Privilege::ALL.into_iter().collect()
    }

    /// Whether the set has `privilege`.
    #[must_use]
    pub fn has(self, privilege: Privilege) -> bool {
        self.0 & (1 << privilege as u32) != 0
    }
}

impl FromIterator<Privilege> for Privileges {
    fn from_iter<T: IntoIterator<Item = Privilege>>(iter: T) -> Self {
        Self(iter.into_iter().fold(0, |set, p| set | (1 << p as u32)))
    }
}

/// An `[[operators]]` entry as the server uses it.
#[derive(Debug, Clone, Default)]
pub struct OperBlock {
    /// The name as configured.
    pub display: String,
    /// The hosts it may be used from; empty: any.
    pub hosts: Vec<String>,
    /// What it allows.
    pub privileges: Privileges,
}

/// A kind of server notice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Watch {
    /// Clients that connect and disconnect.
    Connect,
    /// Bans that are set, removed or end, and clients they refuse.
    Ban,
    /// `KILL`.
    Kill,
    /// `OPER`, successful or not, and changes of the configuration.
    Oper,
    /// Server links.
    Link,
    /// Clients disconnected for flooding.
    Flood,
    /// `SAMODE` and `SAJOIN`.
    Override,
    /// Registered accounts and channels.
    Account,
    /// What plugins do on the network, such as a K-Line. (Every operator is
    /// told about their G-Lines and links.)
    Plugin,
}

impl Watch {
    /// All of them, in the order of the documentation.
    pub const ALL: [Self; 9] = [
        Self::Connect,
        Self::Ban,
        Self::Kill,
        Self::Oper,
        Self::Link,
        Self::Flood,
        Self::Override,
        Self::Account,
        Self::Plugin,
    ];

    /// The name in `MODE <nick> +s`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Ban => "ban",
            Self::Kill => "kill",
            Self::Oper => "oper",
            Self::Link => "link",
            Self::Flood => "flood",
            Self::Override => "override",
            Self::Account => "account",
            Self::Plugin => "plugin",
        }
    }
}

/// The server notices a client is subscribed to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Watches(u32);

impl Watches {
    /// Every topic.
    #[must_use]
    pub fn all() -> Self {
        Self(
            Watch::ALL
                .into_iter()
                .fold(0, |set, t| set | (1 << t as u32)),
        )
    }

    /// Whether the set has `topic`.
    #[must_use]
    pub fn has(self, topic: Watch) -> bool {
        self.0 & (1 << topic as u32) != 0
    }

    /// Whether there is no topic in the set.
    #[must_use]
    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The set after `change`: `connect,ban` (exactly these), or
    /// `+flood,-connect` (relative to the current one).
    ///
    /// # Errors
    ///
    /// The first name that is no topic.
    pub fn changed(self, change: &str) -> Result<Self, &str> {
        let words = || change.split(',').filter(|w| !w.is_empty());
        let relative = words().next().is_some_and(|w| w.starts_with(['+', '-']));
        let mut set = if relative { self.0 } else { 0 };
        for word in words() {
            let (adding, name) = match word.strip_prefix('-') {
                Some(name) => (false, name),
                None => (true, word.strip_prefix('+').unwrap_or(word)),
            };
            let bits = if name.eq_ignore_ascii_case("all") {
                Self::all().0
            } else {
                Watch::ALL
                    .into_iter()
                    .find(|t| t.as_str().eq_ignore_ascii_case(name))
                    .map(|t| 1 << t as u32)
                    .ok_or(word)?
            };
            if adding {
                set |= bits;
            } else {
                set &= !bits;
            }
        }
        Ok(Self(set))
    }

    /// `connect,ban`.
    #[must_use]
    pub fn text(self) -> String {
        Watch::ALL
            .into_iter()
            .filter(|t| self.has(*t))
            .map(Watch::as_str)
            .collect::<Vec<_>>()
            .join(",")
    }
}

impl Server {
    /// What the operator entry `name` allows now; nothing if it is gone.
    #[must_use]
    pub fn oper_privileges(&self, name: &str) -> Privileges {
        self.oper_blocks
            .read()
            .get(&self.fold(name))
            .map(|block| block.privileges)
            // Credentials without a block have no restrictions either (as
            // for the hosts).
            .or_else(|| self.opers.password_hash(name).map(|_| Privileges::all()))
            .unwrap_or_default()
    }

    /// Send a server notice to the local operators subscribed to `topic`.
    /// `text` may name real addresses: it reaches nobody else.
    pub fn snotice(&self, topic: Watch, text: &str) {
        for entry in self.clients_snapshot() {
            let (wanted, nick) = {
                let d = entry.data.lock();
                (d.oper && d.topics.has(topic), d.nick.clone())
            };
            if wanted && self.client_may(&entry, Privilege::Inspect) {
                entry.send_line(
                    Line::server(&self.info.name)
                        .command("NOTICE")
                        .param(&nick)
                        .trailing(&format!("*** {}: {text}", topic.as_str())),
                );
            }
        }
    }

    /// Whether a local client is an operator with `privilege`.
    #[must_use]
    pub fn client_may(&self, entry: &crate::state::ClientEntry, privilege: Privilege) -> bool {
        let name = {
            let d = entry.data.lock();
            if !d.oper {
                return false;
            }
            d.oper_name.clone()
        };
        name.is_some_and(|name| self.oper_privileges(&name).has(privilege))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn privileges_have_unique_names_and_bits() {
        for p in Privilege::ALL {
            assert_eq!(Privilege::parse(p.as_str()), Some(p));
            let only: Privileges = [p].into_iter().collect();
            assert!(Privilege::ALL.into_iter().all(|q| only.has(q) == (p == q)));
            assert!(Privileges::all().has(p));
        }
        assert_eq!(Privilege::parse("root"), None);
    }

    #[test]
    fn topics_are_set_or_changed() {
        let set = Watches::default().changed("connect,Ban").unwrap();
        assert_eq!(set.text(), "connect,ban");
        assert_eq!(set.changed("+flood,-connect").unwrap().text(), "ban,flood");
        assert_eq!(set.changed("kill").unwrap().text(), "kill");
        assert_eq!(set.changed("-all").unwrap(), Watches::default());
        assert_eq!(set.changed("all").unwrap(), Watches::all());
        assert_eq!(set.changed("ban,nope"), Err("nope"));
    }
}
