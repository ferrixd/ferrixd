//! TS6 bridge — linking with charybdis-family IRCds (solanum).
//!
//! ferrixd's native S2S protocol (see [`crate::s2s`]) is the internal lingua
//! franca: every state change crosses the network as a [`LinkMessage`]. This
//! module translates at the edge, so a TS6 peer looks like any other link:
//!
//! - **outbound**: the link's mailbox receives native lines exactly like a
//!   ferrix peer; the TS6 writer task decodes each one and re-encodes it as
//!   TS6 (`EUID`, `SJOIN`, `TMODE`, …) via [`encode_outbound`].
//! - **inbound**: TS6 lines are parsed into [`Ts6In`] events, applied to
//!   server state, and forwarded to other links re-encoded as native
//!   [`LinkMessage`]s.
//!
//! ferrixd UIDs (`<SID><decimal client id>`) are not valid TS6 IDs (exactly
//! nine chars: a 3-char SID plus six `[A-Z0-9]`), so a per-link [`UidMapper`]
//! allocates TS6-shaped aliases and translates references in both directions.
//!
//! The reference implementation is solanum: its `doc/technical/ts6.md`, and
//! its source where the two differ (noted at the frames concerned).
//! `ci/federation/interop.py ts6` runs the bridge against a real one.
//!
//! Deliberate simplifications, documented in the book: nick timestamps sent
//! to the peer are our wall clock, so a nick collision across the bridge may
//! end differently than inside either network. Channel timestamps are real,
//! and channel conflicts follow the TS6 rules on both sides.

use std::collections::{HashMap, HashSet};

use bytes::Bytes;
use ferrix_protocol::{Command, Message};

use crate::s2s::LinkMessage;
use crate::state::{MUTE_PREFIX, MemberPrefix, Server, now_unix};
use crate::wire::Line;

/// The CAPAB set we advertise: quit storms, ban/except/invex bursts, extended
/// user introductions, encapsulated commands, topic bursts, and messages to a
/// channel's `@`/`+` members only (`CHW`).
pub const OUR_CAPAB: &str = "QS EX IE CHW EUID ENCAP TB";

/// Bytes one line may take on a TS6 link, less the CRLF.
const TS6_LINE_BYTES: usize = 510;

/// The longest host name a TS6 server accepts for a user.
const TS6_HOST_BYTES: usize = 63;

/// The longest user name a TS6 server accepts for a user.
const TS6_USER_BYTES: usize = 10;

/// The channel flags both sides know under the same letter and meaning.
///
/// `C` (no CTCP) is an extension module on solanum; a server without it
/// ignores the letter.
const SHARED_FLAGS: &str = "Cimnpst";

/// Whether `s` is a well-formed TS6 SID: `[0-9][A-Z0-9][A-Z0-9]`.
#[must_use]
pub fn valid_sid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 3
        && b[0].is_ascii_digit()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Whether `s` is a well-formed TS6 UID: a SID followed by six `[A-Z0-9]`.
#[must_use]
pub fn valid_uid(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 9
        && s.get(..3).is_some_and(valid_sid)
        && b[3..]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}

/// Bidirectional ferrix-UID ↔ TS6-UID aliasing for one TS6 link.
///
/// UIDs that are already TS6-shaped (notably those of users introduced *by*
/// TS6 peers) pass through unchanged; ferrix UIDs get an alias under the same
/// SID, so the origin server of every identifier is preserved.
#[derive(Debug, Default)]
pub struct UidMapper {
    to_ts6: HashMap<String, String>,
    to_ferrix: HashMap<String, String>,
    next: u64,
    /// Whether the lines being encoded are our burst: what it says about a
    /// channel is merged by the peer, never taken away from it.
    pub bursting: bool,
    /// The users the peer was told about, as of the last line encoded. Lines
    /// wait in a queue, so what the server knows by now can be ahead of them.
    identities: HashMap<String, Identity>,
}

/// What a `SIGNON` says about a user.
#[derive(Debug)]
struct Identity {
    nick: String,
    user: String,
    host: String,
    /// `0` if logged out.
    account: String,
}

impl UidMapper {
    /// The TS6-shaped identifier for a ferrix UID, allocating an alias on
    /// first use. `None` if the UID's SID prefix is not TS6-shaped (such a
    /// user cannot be represented on a TS6 link).
    pub fn to_ts6(&mut self, ferrix_uid: &str) -> Option<String> {
        if valid_uid(ferrix_uid) {
            return Some(ferrix_uid.to_owned());
        }
        if let Some(alias) = self.to_ts6.get(ferrix_uid) {
            return Some(alias.clone());
        }
        let sid = ferrix_uid.get(..3).filter(|s| valid_sid(s))?;
        let alias = format!("{sid}{}", encode_id(self.next));
        self.next += 1;
        self.to_ts6.insert(ferrix_uid.to_owned(), alias.clone());
        self.to_ferrix.insert(alias.clone(), ferrix_uid.to_owned());
        Some(alias)
    }

    /// Follow what `msg` tells the peer about a user.
    fn note_identity(&mut self, msg: &LinkMessage, server: &Server) {
        let account = |name: &str| if name == "*" { "0" } else { name }.to_owned();
        match msg {
            LinkMessage::Uid {
                uid,
                nick,
                user,
                host,
                account: name,
                ..
            } => {
                let identity = Identity {
                    nick: nick.clone(),
                    user: user.clone(),
                    host: host.clone(),
                    account: account(name),
                };
                self.identities.insert(uid.clone(), identity);
            }
            LinkMessage::Nick { uid, nick } => {
                if let Some(known) = self.identities.get_mut(uid) {
                    known.nick.clone_from(nick);
                }
            }
            LinkMessage::Schghost { uid, host, user } => {
                if let Some(known) = self.identities.get_mut(uid) {
                    known.host.clone_from(host);
                    if let Some(user) = user {
                        known.user.clone_from(user);
                    }
                }
            }
            LinkMessage::Saccount { uid, account: name } => {
                if let Some(known) = self.identities.get_mut(uid) {
                    known.account = account(name);
                }
            }
            LinkMessage::Quit { uid, .. } | LinkMessage::Kill { uid, .. } => {
                self.identities.remove(uid);
            }
            // The users behind it are gone without a line of their own.
            LinkMessage::Squit { .. } => {
                self.identities
                    .retain(|uid, _| server.nick_of_uid(uid).is_some());
            }
            _ => {}
        }
    }

    /// `:<uid> SIGNON <nick> <user> <host> <ts> <account|0>`: all of a user's
    /// identity at once.
    fn signon(&mut self, uid: &str) -> Vec<Bytes> {
        let (Some(alias), Some(known)) = (self.to_ts6(uid), self.identities.get(uid)) else {
            return Vec::new();
        };
        vec![
            Line::server(&alias)
                .command("SIGNON")
                .param(&known.nick)
                .param(&ts6_user(&known.user))
                .param(&ts6_host(&known.host))
                .param(&now_unix().to_string())
                .param(&known.account)
                .build(),
        ]
    }

    /// The ferrix UID behind a TS6 identifier: an allocated alias maps back,
    /// anything else (a TS6-native UID) passes through unchanged.
    #[must_use]
    pub fn to_ferrix(&self, ts6_uid: &str) -> String {
        self.to_ferrix
            .get(ts6_uid)
            .cloned()
            .unwrap_or_else(|| ts6_uid.to_owned())
    }
}

/// The six-character suffix for the `n`-th allocated alias: first char a
/// letter (as charybdis generates), the rest base-36.
fn encode_id(n: u64) -> String {
    const ALPHA: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut out = [b'A'; 6];
    out[0] = ALPHA[usize::try_from((n / 36_u64.pow(5)) % 26).unwrap_or(0)];
    let mut rest = n % 36_u64.pow(5);
    for slot in out[1..].iter_mut().rev() {
        *slot = ALPHA[usize::try_from(rest % 36).unwrap_or(0)];
        rest /= 36;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A semantic inbound TS6 event (raw TS6 identifiers, not yet unaliased).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ts6In {
    /// `PASS <password> TS 6 :<sid>`
    Pass { password: String, sid: String },
    /// `CAPAB :<caps>`
    Capab { caps: Vec<String> },
    /// `SERVER <name> <hop> :<description>`
    Server { name: String, description: String },
    /// `SVINFO <max> <min> 0 :<time>` — TS version negotiation.
    Svinfo { max: u32, min: u32 },
    /// `:<uplink> SID <name> <hop> <sid> :<description>`
    Sid {
        name: String,
        sid: String,
        uplink: Option<String>,
        description: String,
    },
    /// `:<sid> EUID …` / `:<sid> UID …` — a user introduction.
    Euid {
        sid: Option<String>,
        uid: String,
        nick: String,
        user: String,
        host: String,
        account: Option<String>,
        realname: String,
        /// The user modes it arrives with (`+i`, `+oi`, …).
        umodes: String,
    },
    /// `:<uid> NICK <newnick> [<ts>]`
    Nick { uid: String, nick: String },
    /// `:<uid> QUIT :<reason>`
    Quit { uid: String, reason: String },
    /// `:<sid> SJOIN <ts> <chan> <modes> [<args>…] :<members>`
    Sjoin {
        channel: String,
        /// The peer's channel-creation timestamp (TS6 resolves netjoin
        /// conflicts in favour of the older channel).
        ts: u64,
        members: Vec<(String, MemberPrefix)>,
        flags: String,
        args: Vec<String>,
    },
    /// `:<uid> JOIN <ts> <chan> +`
    Join {
        uid: String,
        channel: String,
        /// The peer's channel-creation timestamp.
        ts: u64,
    },
    /// `:<uid> PART <chan>{,<chan>} [:<reason>]`
    Part {
        uid: String,
        channels: String,
        reason: String,
    },
    /// `:<uid> JOIN 0` — the user leaves every channel.
    PartAll { uid: String },
    /// `:<sid> BMASK <ts> <chan> <b|e|I|q> :<masks>` — a list in a burst.
    Bmask {
        source: String,
        channel: String,
        ts: u64,
        letter: char,
        masks: Vec<String>,
    },
    /// `:<uid> PRIVMSG|NOTICE <target> :<text>`
    Msg {
        source: String,
        target: String,
        notice: bool,
        text: String,
    },
    /// `:<source> TMODE <ts> <chan> <modes> [<args>…]`
    Tmode {
        source: String,
        channel: String,
        /// The peer's channel-creation timestamp.
        ts: u64,
        flags: String,
        args: Vec<String>,
    },
    /// `:<source> KICK <chan> <target> [:<reason>]`
    Kick {
        source: String,
        channel: String,
        target: String,
        reason: String,
    },
    /// `:<uid> TOPIC <chan> :<text>`, or from a server
    /// `:<sid> TOPIC <chan> <setby> <ts> :<text>`
    Topic {
        source: String,
        channel: String,
        /// Setter and time, when the frame names them.
        set: Option<(String, u64)>,
        text: String,
    },
    /// `:<sid> TB <chan> <ts> [<setby>] :<text>` or
    /// `:<source> ETB <chants> <chan> <ts> <setby> :<text>` — topic burst.
    Tb {
        channel: String,
        set_at: u64,
        set_by: String,
        text: String,
    },
    /// `:<uid> AWAY [:<reason>]`
    Away { uid: String, reason: Option<String> },
    /// `:<source> KILL <target> :<path>`
    Kill { target: String, reason: String },
    /// `:<source> SQUIT <sid> :<reason>`
    Squit { sid: String, reason: String },
    /// `PING <origin> [<dest>]`
    Ping { origin: String },
    /// `:<uid> ENCAP * LOGIN <account>`
    Login {
        uid: String,
        account: Option<String>,
    },
    /// `:<sid> ENCAP * SU <uid> [<account>]`: services log a user in or out.
    Su {
        source: String,
        uid: String,
        account: Option<String>,
    },
    /// `:<uid> MODE <uid> :<umodes>` — a user's own modes.
    Umode { uid: String, flags: String },
    /// `:<uid> SIGNON <nick> <user> <host> <ts> <account|0>` — a login or
    /// logout that may change nick, user name and host with it.
    Signon {
        uid: String,
        nick: String,
        user: String,
        host: String,
        account: Option<String>,
    },
    /// `:<source> WALLOPS :<text>` (also `OPERWALL`/`GLOBOPS`) — an operator
    /// broadcast, fanned out to our `+w` users.
    Wallops { source: String, text: String },
    /// `:<sid> ENCAP * CHGHOST <uid> <host>` / `:<source> CHGHOST <uid> <host>`
    ChgHost { uid: String, host: String },
    /// `:<uid> INVITE <target> <channel> [<ts>]`
    Invite {
        source: String,
        target: String,
        channel: String,
    },
    /// `:<sid> SAVE <uid> <ts>` — the peer resolved a nick collision by renaming
    /// the loser to its UID. Without applying it the two networks would keep
    /// different nicks for the same user.
    Save { uid: String },
    /// `ERROR :<reason>`
    Error { reason: String },
    /// Recognised but deliberately not bridged (PONG, KLINE, …).
    Ignore,
    /// Not a command we know; carried for logging.
    Unknown(String),
}

impl Ts6In {
    /// Whether this is about a `&` channel. Those are local to one server, so
    /// a peer has no say in ours (see `LinkMessage::names_local_channel`).
    #[must_use]
    pub fn names_local_channel(&self) -> bool {
        let local = |name: &str| {
            name.split(',').any(|name| {
                crate::casemap::is_local_channel(name.trim_start_matches(['@', '+', ':']))
            })
        };
        match self {
            Ts6In::Sjoin { channel, .. }
            | Ts6In::Join { channel, .. }
            | Ts6In::Bmask { channel, .. }
            | Ts6In::Tmode { channel, .. }
            | Ts6In::Kick { channel, .. }
            | Ts6In::Topic { channel, .. }
            | Ts6In::Tb { channel, .. }
            | Ts6In::Invite { channel, .. } => local(channel),
            Ts6In::Part { channels, .. } => local(channels),
            Ts6In::Msg { target, .. } => local(target),
            _ => false,
        }
    }
}

/// Parse one decoded TS6 line into a semantic event. Malformed known commands
/// come back as [`Ts6In::Ignore`] (dropped, never a link error): a TS6 peer
/// may legitimately send extended forms we don't track.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn parse_ts6(msg: &Message<'_>) -> Ts6In {
    let source = msg.source.as_ref().map(|s| s.name.to_owned());
    let Command::Named(name) = msg.command else {
        return Ts6In::Ignore; // numerics are informational on a link
    };
    let p = msg.params.as_slice();
    let s = |i: usize| p.get(i).map(|v| (*v).to_owned());
    let src = || source.clone().unwrap_or_default();
    match name.to_ascii_uppercase().as_str() {
        "PASS" => {
            // PASS <password> TS 6 :<sid>
            let ts6 = p.get(1).is_some_and(|v| v.eq_ignore_ascii_case("TS"))
                && p.get(2).is_some_and(|v| *v == "6");
            match (ts6, s(0), s(3)) {
                (true, Some(password), Some(sid)) => Ts6In::Pass { password, sid },
                _ => Ts6In::Ignore,
            }
        }
        "CAPAB" => Ts6In::Capab {
            caps: p
                .last()
                .map(|v| v.split_whitespace().map(str::to_owned).collect())
                .unwrap_or_default(),
        },
        "SERVER" => match (s(0), s(2)) {
            (Some(name), Some(description)) => Ts6In::Server { name, description },
            _ => Ts6In::Ignore,
        },
        "SVINFO" => match (
            p.first().and_then(|v| v.parse().ok()),
            p.get(1).and_then(|v| v.parse().ok()),
        ) {
            (Some(max), Some(min)) => Ts6In::Svinfo { max, min },
            _ => Ts6In::Ignore,
        },
        "SID" => match (s(0), s(2), s(3)) {
            (Some(name), Some(sid), Some(description)) => Ts6In::Sid {
                name,
                sid,
                uplink: source,
                description,
            },
            _ => Ts6In::Ignore,
        },
        // EUID nick hop ts umodes user host ip uid realhost account :gecos
        "EUID" => match (s(0), s(4), s(5), s(7), s(9), s(10)) {
            (Some(nick), Some(user), Some(host), Some(uid), Some(account), Some(realname)) => {
                Ts6In::Euid {
                    sid: source,
                    uid,
                    nick,
                    user,
                    host,
                    account: (account != "*").then_some(account),
                    realname,
                    umodes: s(3).unwrap_or_default(),
                }
            }
            _ => Ts6In::Ignore,
        },
        // UID nick hop ts umodes user host ip uid :gecos
        "UID" => match (s(0), s(4), s(5), s(7), s(8)) {
            (Some(nick), Some(user), Some(host), Some(uid), Some(realname)) => Ts6In::Euid {
                sid: source,
                uid,
                nick,
                user,
                host,
                account: None,
                realname,
                umodes: s(3).unwrap_or_default(),
            },
            _ => Ts6In::Ignore,
        },
        "NICK" => match s(0) {
            Some(nick) => Ts6In::Nick { uid: src(), nick },
            None => Ts6In::Ignore,
        },
        "QUIT" => Ts6In::Quit {
            uid: src(),
            reason: s(0).unwrap_or_default(),
        },
        "SJOIN" => {
            // SJOIN <ts> <chan> <modes> [<args>…] :<members>
            let (Some(channel), Some(flags), Some(members)) = (s(1), s(2), p.last()) else {
                return Ts6In::Ignore;
            };
            let args: Vec<String> = p
                .get(3..p.len().saturating_sub(1))
                .unwrap_or_default()
                .iter()
                .map(|a| (*a).to_owned())
                .collect();
            let members = members
                .split_whitespace()
                .map(|m| {
                    let op = m.contains('@');
                    let voice = m.contains('+');
                    let uid = m.trim_start_matches(['@', '+']);
                    (uid.to_owned(), MemberPrefix { op, voice })
                })
                .collect();
            Ts6In::Sjoin {
                channel,
                // The peer's channel TS decides netjoin conflicts; unparseable
                // means "unknown" (0), which never resolves.
                ts: p.first().and_then(|v| v.parse().ok()).unwrap_or(0),
                members,
                flags,
                args,
            }
        }
        "JOIN" if p.len() == 1 && p[0] == "0" => Ts6In::PartAll { uid: src() },
        "BMASK" => match (s(1), s(2), s(3)) {
            (Some(channel), Some(letter), Some(masks)) => Ts6In::Bmask {
                source: src(),
                channel,
                ts: p.first().and_then(|v| v.parse().ok()).unwrap_or(0),
                letter: letter.chars().next().unwrap_or(' '),
                masks: masks.split_whitespace().map(str::to_owned).collect(),
            },
            _ => Ts6In::Ignore,
        },
        "JOIN" => match s(1) {
            // JOIN <ts> <chan> + — a post-burst single-user join.
            Some(channel) => Ts6In::Join {
                uid: src(),
                channel,
                ts: p.first().and_then(|v| v.parse().ok()).unwrap_or(0),
            },
            None => Ts6In::Ignore,
        },
        "PART" => match s(0) {
            Some(channels) => Ts6In::Part {
                uid: src(),
                channels,
                reason: s(1).unwrap_or_default(),
            },
            None => Ts6In::Ignore,
        },
        "PRIVMSG" | "NOTICE" => match (s(0), s(1)) {
            (Some(target), Some(text)) => Ts6In::Msg {
                source: src(),
                target,
                notice: name.eq_ignore_ascii_case("NOTICE"),
                text,
            },
            _ => Ts6In::Ignore,
        },
        "TMODE" => match (s(1), s(2)) {
            (Some(channel), Some(flags)) => Ts6In::Tmode {
                source: src(),
                channel,
                ts: p.first().and_then(|v| v.parse().ok()).unwrap_or(0),
                flags,
                args: p
                    .get(3..)
                    .unwrap_or_default()
                    .iter()
                    .map(|a| (*a).to_owned())
                    .collect(),
            },
            _ => Ts6In::Ignore,
        },
        "KICK" => match (s(0), s(1)) {
            (Some(channel), Some(target)) => Ts6In::Kick {
                source: src(),
                channel,
                target,
                reason: s(2).unwrap_or_default(),
            },
            _ => Ts6In::Ignore,
        },
        "TOPIC" => match (s(0), p.len()) {
            // A server names the setter and time: TOPIC <chan> <who> <ts> :<text>
            (Some(channel), 4..) => Ts6In::Topic {
                source: src(),
                channel,
                set: s(1).zip(p[2].parse().ok()),
                text: s(3).unwrap_or_default(),
            },
            (Some(channel), _) => Ts6In::Topic {
                source: src(),
                channel,
                set: None,
                text: s(1).unwrap_or_default(),
            },
            (None, _) => Ts6In::Ignore,
        },
        // ETB <chants> <chan> <ts> <setby> :<text>
        "ETB" => match (s(1), p.get(2).and_then(|v| v.parse().ok()), s(3), s(4)) {
            // Nothing to merge in an emptied topic: it was cleared.
            (Some(channel), Some(set_at), Some(set_by), Some(text)) if text.is_empty() => {
                Ts6In::Topic {
                    source: src(),
                    channel,
                    set: Some((set_by, set_at)),
                    text,
                }
            }
            (Some(channel), Some(set_at), Some(set_by), Some(text)) => Ts6In::Tb {
                channel,
                set_at,
                set_by,
                text,
            },
            _ => Ts6In::Ignore,
        },
        "TB" => {
            // TB <chan> <ts> [<setby>] :<text>
            let (Some(channel), Some(set_at), Some(text)) = (
                s(0),
                p.get(1).and_then(|v| v.parse().ok()),
                p.last().map(|v| (*v).to_owned()),
            ) else {
                return Ts6In::Ignore;
            };
            let set_by = if p.len() >= 4 {
                s(2).unwrap_or_default()
            } else {
                "*".to_owned()
            };
            Ts6In::Tb {
                channel,
                set_at,
                set_by,
                text,
            }
        }
        "AWAY" => Ts6In::Away {
            uid: src(),
            reason: s(0).filter(|r| !r.is_empty()),
        },
        "KILL" => match s(0) {
            Some(target) => Ts6In::Kill {
                target,
                reason: s(1).unwrap_or_else(|| "Killed".to_owned()),
            },
            None => Ts6In::Ignore,
        },
        "SQUIT" => match s(0) {
            Some(sid) => Ts6In::Squit {
                sid,
                reason: s(1).unwrap_or_default(),
            },
            None => Ts6In::Ignore,
        },
        "PING" => Ts6In::Ping {
            origin: s(0).or(source).unwrap_or_default(),
        },
        "ENCAP" => match p.get(1).map(|v| v.to_ascii_uppercase()).as_deref() {
            Some("LOGIN") => Ts6In::Login {
                uid: src(),
                account: s(2),
            },
            Some("SU") => match s(2) {
                Some(uid) => Ts6In::Su {
                    source: src(),
                    uid,
                    account: s(3).filter(|a| !a.is_empty() && a != "*"),
                },
                None => Ts6In::Ignore,
            },
            // ENCAP * CHGHOST <uid> <host> — the form we ourselves emit.
            Some("CHGHOST") => match (s(2), s(3)) {
                (Some(uid), Some(host)) => Ts6In::ChgHost { uid, host },
                _ => Ts6In::Ignore,
            },
            _ => Ts6In::Ignore,
        },
        // MODE <uid> :<umodes>, or the deprecated channel form without a TS.
        "MODE" => match (s(0), s(1)) {
            (Some(channel), Some(flags)) if channel.starts_with('#') => Ts6In::Tmode {
                source: src(),
                channel,
                ts: 0,
                flags,
                args: p[2..].iter().map(|a| (*a).to_owned()).collect(),
            },
            (Some(uid), Some(flags)) if source.as_deref() == Some(uid.as_str()) => {
                Ts6In::Umode { uid, flags }
            }
            _ => Ts6In::Ignore,
        },
        // SIGNON <nick> <user> <host> <ts> <account|0>
        "SIGNON" => match (s(0), s(1), s(2), s(4)) {
            (Some(nick), Some(user), Some(host), Some(account)) => Ts6In::Signon {
                uid: src(),
                nick,
                user,
                host,
                account: (account != "0" && account != "*").then_some(account),
            },
            _ => Ts6In::Ignore,
        },
        // Operator broadcasts, in all three spellings solanum may use.
        "WALLOPS" | "OPERWALL" | "GLOBOPS" => match s(0) {
            Some(text) => Ts6In::Wallops {
                source: src(),
                text,
            },
            None => Ts6In::Ignore,
        },
        // Bare CHGHOST (some TS6 dialects skip the ENCAP wrapper).
        "CHGHOST" => match (s(0), s(1)) {
            (Some(uid), Some(host)) => Ts6In::ChgHost { uid, host },
            _ => Ts6In::Ignore,
        },
        "INVITE" => match (s(0), s(1)) {
            (Some(target), Some(channel)) => Ts6In::Invite {
                source: src(),
                target,
                channel,
            },
            _ => Ts6In::Ignore,
        },
        "SAVE" => match s(0) {
            Some(uid) => Ts6In::Save { uid },
            None => Ts6In::Ignore,
        },
        "ERROR" => Ts6In::Error {
            reason: s(0).unwrap_or_default(),
        },
        "PONG" | "SVINFO2" | "RESV" | "UNRESV" | "XLINE" | "UNXLINE" | "BAN" | "MLOCK" | "EOB"
        | "SNOTE" | "CONNECT" | "ADMIN" | "INFO" | "LINKS" | "MOTD" | "STATS" | "TIME"
        | "TRACE" | "USERS" | "VERSION" | "WHOIS" | "LOCOPS" | "REHASH" | "DLINE" | "UNDLINE"
        | "KLINE" | "UNKLINE" | "NICKDELAY" | "KNOCK" | "CERTFP" | "OPER" => Ts6In::Ignore,
        other => Ts6In::Unknown(other.to_owned()),
    }
}

/// One mode change: whether it sets, the letter, and its argument.
type ModeStep = (bool, char, Option<String>);

/// Split a mode string into its steps. `takes_arg` says which letters carry an
/// argument (when setting, when removing) in the dialect it is written in.
fn mode_steps(flags: &str, args: &[String], takes_arg: fn(bool, char) -> bool) -> Vec<ModeStep> {
    let mut rest = args.iter();
    let mut adding = true;
    let mut steps = Vec::new();
    for c in flags.chars() {
        match c {
            '+' => adding = true,
            '-' => adding = false,
            c if takes_arg(adding, c) => steps.push((adding, c, rest.next().cloned())),
            c => steps.push((adding, c, None)),
        }
    }
    steps
}

/// The inverse of [`mode_steps`]; no steps give an empty string.
fn join_steps(steps: Vec<ModeStep>) -> (String, Vec<String>) {
    let mut flags = String::new();
    let mut args = Vec::new();
    let mut sign = None;
    for (adding, letter, arg) in steps {
        if sign != Some(adding) {
            flags.push(if adding { '+' } else { '-' });
            sign = Some(adding);
        }
        flags.push(letter);
        args.extend(arg);
    }
    (flags, args)
}

/// Which modes carry an argument on a TS6 link. More than we support: an
/// unknown one that has an argument must not shift the ones after it.
fn ts6_takes_arg(adding: bool, letter: char) -> bool {
    matches!(letter, 'o' | 'v' | 'b' | 'e' | 'I' | 'q' | 'k')
        || (adding && matches!(letter, 'l' | 'f' | 'j'))
}

/// Which modes carry an argument in our own dialect (`-k` has none).
fn ferrix_takes_arg(adding: bool, letter: char) -> bool {
    matches!(letter, 'o' | 'v' | 'b' | 'e' | 'I') || (adding && matches!(letter, 'k' | 'l'))
}

/// A list mask as a TS6 peer writes it: the account extban is `$a:` there.
/// `None` for a mask that cannot be sent.
fn mask_to_ts6(mask: &str) -> Option<String> {
    // A mask with a leading `:` makes solanum drop the link, and it takes
    // what follows a `$` for the channel to forward to.
    if mask.is_empty() || mask.starts_with(':') || mask.contains(' ') {
        return None;
    }
    Some(match mask.strip_prefix("~a:") {
        Some(account) => format!("$a:{}", account.replace('$', "?")),
        None => mask.replace('$', "?"),
    })
}

/// A list mask as we write it. `None` for an extended ban of a kind we do not
/// have: read as an ordinary mask it would match other users.
fn mask_to_ferrix(mask: &str) -> Option<String> {
    let (account, rest) = match mask.strip_prefix("$a:") {
        Some(rest) => (true, rest),
        None if mask.starts_with('$') => return None,
        None => (false, mask),
    };
    // `<mask>$<channel>` forwards the banned user; we only ban.
    let rest = rest.split('$').next().unwrap_or(rest);
    if rest.is_empty() {
        return None;
    }
    Some(if account {
        format!("~a:{rest}")
    } else {
        rest.to_owned()
    })
}

/// Translate inbound TS6 modes: `o`/`v` targets that are our users get their
/// UID back, masks our spelling, and modes we do not have are dropped with
/// their arguments. The flags are empty when nothing is left.
#[must_use]
pub fn modes_to_ferrix(flags: &str, args: &[String], mapper: &UidMapper) -> (String, Vec<String>) {
    let steps = mode_steps(flags, args, ts6_takes_arg)
        .into_iter()
        .filter_map(|(adding, letter, arg)| {
            let arg = match letter {
                'o' | 'v' => Some(mapper.to_ferrix(&arg?)),
                'b' | 'e' | 'I' => Some(mask_to_ferrix(&arg?)?),
                // Their quiet list is our mute.
                'q' => {
                    let mask = format!("{MUTE_PREFIX}{}", mask_to_ferrix(&arg?)?);
                    return Some((adding, 'b', Some(mask)));
                }
                'k' | 'l' if adding => Some(arg?),
                'k' | 'l' => None, // TS6 sends `-k *`, we send `-k`
                c if SHARED_FLAGS.contains(c) => None,
                _ => return None,
            };
            Some((adding, letter, arg))
        })
        .collect();
    join_steps(steps)
}

/// Translate our modes for a TS6 peer, step by step.
fn modes_to_ts6(flags: &str, args: &[String], mapper: &mut UidMapper) -> Vec<ModeStep> {
    mode_steps(flags, args, ferrix_takes_arg)
        .into_iter()
        .filter_map(|(adding, letter, arg)| {
            let arg = match letter {
                'o' | 'v' => Some(mapper.to_ts6(&arg?)?),
                'b' | 'e' | 'I' => {
                    let arg = arg?;
                    // It knows no ends: it is told when the end has come.
                    let arg = crate::timedban::mask(&arg);
                    match arg.strip_prefix(MUTE_PREFIX) {
                        // A mute is an entry of the quiet list there. An
                        // exception from quiets alone does not exist.
                        Some(inner) if letter == 'b' => {
                            return Some((adding, 'q', Some(mask_to_ts6(inner)?)));
                        }
                        Some(_) => return None,
                        None => Some(mask_to_ts6(arg)?),
                    }
                }
                'k' | 'l' if adding => Some(arg?),
                'k' => Some("*".to_owned()),
                'l' => None,
                // `+a` and our `+q` (no membership events) mean nothing, or
                // something else, to a TS6 server.
                c if SHARED_FLAGS.contains(c) => None,
                _ => return None,
            };
            Some((adding, letter, arg))
        })
        .collect()
}

/// Whether a channel (or `@#channel` message target) exists for a TS6 peer:
/// it has no modeless `+channels`, and `&channels` never leave a server.
fn bridged_channel(name: &str) -> bool {
    name.trim_start_matches(['@', '+']).starts_with('#')
}

/// `host` as a TS6 server accepts it. Anything else makes it kill the user.
fn ts6_host(host: &str) -> String {
    let mut out: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '/' | ':') {
                c
            } else {
                '-'
            }
        })
        .collect();
    // A leading `:` would start the line's last parameter.
    if out.starts_with(':') {
        out.insert(0, '0');
    }
    out.truncate(TS6_HOST_BYTES);
    if out.is_empty() {
        "unknown".to_owned()
    } else {
        out
    }
}

/// `user` as a TS6 server accepts it (see [`ts6_host`]).
fn ts6_user(user: &str) -> String {
    let out: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || "-.[]\\^_`{|}~".contains(*c))
        .take(TS6_USER_BYTES)
        .collect();
    if out.is_empty() {
        "user".to_owned()
    } else {
        out
    }
}

/// The user modes a TS6 server tracks for remote users as we do: `o` and `i`.
/// Empty when `flags` has neither.
#[must_use]
pub fn shared_umodes(flags: &str) -> String {
    let steps = mode_steps(flags, &[], |_, _| false)
        .into_iter()
        .filter(|(_, letter, _)| matches!(letter, 'o' | 'i'))
        .collect();
    join_steps(steps).0
}

/// The display prefix for a burst member: `@` (op), `+` (voice), both, or none.
fn member_prefix_str(prefix: MemberPrefix) -> &'static str {
    match (prefix.op, prefix.voice) {
        (true, true) => "@+",
        (true, false) => "@",
        (false, true) => "+",
        (false, false) => "",
    }
}

/// Encode one native [`LinkMessage`] as zero or more TS6 lines.
///
/// `server` supplies identity, nick→UID resolution, and channel timestamps;
/// `mapper` supplies TS6 aliases for ferrix UIDs; `peer_caps` is the peer's
/// negotiated CAPAB set (controls `EUID` vs `UID` and `TB`).
#[allow(clippy::too_many_lines)]
pub fn encode_outbound(
    msg: &LinkMessage,
    server: &Server,
    mapper: &mut UidMapper,
    peer_caps: &HashSet<String>,
) -> Vec<Bytes> {
    let our_sid = server.info.sid.as_str();
    let our_name = server.info.name.as_str();
    // Resolve a display source (`nick!user@host` or nick) to a TS6 identifier.
    let uid_for_source = |mapper: &mut UidMapper, source: &str| -> Option<String> {
        let nick = source.split('!').next().unwrap_or(source);
        let folded = server.fold(nick);
        if let Some(client) = server.find_client(&folded) {
            return mapper.to_ts6(&server.local_uid(client.id));
        }
        server
            .find_remote_user(&folded)
            .and_then(|u| mapper.to_ts6(&u.uid))
    };
    // The TS6 identifier of whoever made a change: a user, or the server a
    // plugin or service acted for (`*` is this one).
    let actor = |mapper: &mut UidMapper, source: &str| -> Option<String> {
        if source == "*" {
            return Some(our_sid.to_owned());
        }
        server
            .sid_of_server_name(source)
            .filter(|sid| valid_sid(sid))
            .or_else(|| mapper.to_ts6(source))
    };
    let sender = |mapper: &mut UidMapper, source: &str| -> Option<String> {
        uid_for_source(mapper, source).or_else(|| {
            server
                .sid_of_server_name(source)
                .filter(|sid| valid_sid(sid))
        })
    };
    let channel_ts = |channel: &str| {
        server
            .find_channel(&server.fold(channel))
            .map_or_else(now_unix, |c| c.data.lock().created_at)
    };
    mapper.note_identity(msg, server);
    match msg {
        LinkMessage::Uid {
            sid,
            uid,
            nick,
            user,
            host,
            account,
            realname,
            ..
        } => {
            let Some(alias) = mapper.to_ts6(uid) else {
                return Vec::new();
            };
            let ts = now_unix().to_string();
            let (oper, invisible) = server.oper_and_invisible(uid);
            let mut umodes = "+".to_owned();
            umodes.extend(invisible.then_some('i'));
            umodes.extend(oper.then_some('o'));
            let (user, host) = (ts6_user(user), ts6_host(host));
            // solanum drops the link over an empty real name.
            let realname = if realname.trim().is_empty() {
                nick
            } else {
                realname
            };
            let introduction = |command: &'static str| {
                Line::server(sid)
                    .command(command)
                    .param(nick)
                    .param("2")
                    .param(&ts)
                    .param(&umodes)
                    .param(&user)
                    .param(&host)
                    .param("0")
                    .param(&alias)
            };
            let mut lines = Vec::new();
            if peer_caps.contains("EUID") {
                lines.push(
                    introduction("EUID")
                        .param(&host)
                        .param(account)
                        .trailing(realname)
                        .build(),
                );
            } else {
                lines.push(introduction("UID").trailing(realname).build());
                if account != "*" {
                    lines.push(login_line(&alias, account));
                }
            }
            if umodes.contains('o') {
                lines.push(oper_line(&alias));
            }
            lines
        }
        LinkMessage::Nick { uid, nick } => match mapper.to_ts6(uid) {
            Some(alias) => vec![
                Line::server(&alias)
                    .command("NICK")
                    .param(nick)
                    .trailing(&now_unix().to_string())
                    .build(),
            ],
            None => Vec::new(),
        },
        LinkMessage::Quit { uid, reason } => match mapper.to_ts6(uid) {
            Some(alias) => vec![
                Line::server(&alias)
                    .command("QUIT")
                    .trailing(reason)
                    .build(),
            ],
            None => Vec::new(),
        },
        // TS6 has no msgid/server-time on the wire; the origin identity is
        // dropped at the bridge and the far side mints its own.
        LinkMessage::UserMessage {
            source,
            target,
            notice,
            text,
            ..
        } => {
            let (Some(src), Some(dst)) = (sender(mapper, source), uid_for_source(mapper, target))
            else {
                return Vec::new();
            };
            vec![
                Line::server(&src)
                    .command(if *notice { "NOTICE" } else { "PRIVMSG" })
                    .param(&dst)
                    .trailing(text)
                    .build(),
            ]
        }
        LinkMessage::ChanMessage {
            source,
            channel,
            notice,
            text,
            ..
        } => match sender(mapper, source) {
            Some(src) if bridged_channel(channel) => vec![
                Line::server(&src)
                    .command(if *notice { "NOTICE" } else { "PRIVMSG" })
                    .param(channel)
                    .trailing(text)
                    .build(),
            ],
            _ => Vec::new(),
        },
        // From here on, nothing about a channel the peer cannot have.
        LinkMessage::Sjoin { channel, .. }
        | LinkMessage::Spart { channel, .. }
        | LinkMessage::Stopic { channel, .. }
        | LinkMessage::Smode { channel, .. }
        | LinkMessage::Skick { channel, .. }
        | LinkMessage::Sknock { channel, .. }
        | LinkMessage::Sinvite { channel, .. }
            if !bridged_channel(channel) =>
        {
            Vec::new()
        }
        LinkMessage::Sjoin {
            channel,
            uid,
            op,
            voice,
            ts,
        } => match mapper.to_ts6(uid) {
            Some(alias) => {
                let member = format!(
                    "{}{alias}",
                    member_prefix_str(MemberPrefix {
                        op: *op,
                        voice: *voice
                    })
                );
                // TS6 carries the channel timestamp in SJOIN; use the one the
                // frame carries, falling back to our own view of the channel.
                let ts = if *ts > 0 { *ts } else { channel_ts(channel) };
                vec![
                    Line::server(our_sid)
                        .command("SJOIN")
                        .param(&ts.to_string())
                        .param(channel)
                        .param("+")
                        .trailing(&member)
                        .build(),
                ]
            }
            None => Vec::new(),
        },
        LinkMessage::Spart {
            channel,
            uid,
            reason,
        } => match mapper.to_ts6(uid) {
            Some(alias) => vec![
                Line::server(&alias)
                    .command("PART")
                    .param(channel)
                    .trailing(reason)
                    .build(),
            ],
            None => Vec::new(),
        },
        LinkMessage::Stopic {
            channel,
            source,
            set_by,
            set_at,
            text,
            ..
        } => {
            let from_server = source == "*" || server.sid_of_server_name(source).is_some();
            let Some(src) = actor(mapper, source) else {
                return Vec::new();
            };
            if !from_server {
                return vec![
                    Line::server(&src)
                        .command("TOPIC")
                        .param(channel)
                        .trailing(text)
                        .build(),
                ];
            }
            if source == "*" && text.is_empty() {
                return Vec::new();
            }
            let set_by = set_by.split(' ').next().filter(|s| !s.is_empty());
            let set_by = set_by.unwrap_or(our_name);
            let set_at = set_at.to_string();
            vec![if peer_caps.contains("EOPMOD") {
                // The newer topic wins, as between our own servers.
                Line::server(&src)
                    .command("ETB")
                    .param(&channel_ts(channel).to_string())
                    .param(channel)
                    .param(&set_at)
                    .param(set_by)
                    .trailing(text)
                    .build()
            } else if source != "*" {
                Line::server(&src)
                    .command("TOPIC")
                    .param(channel)
                    .param(set_by)
                    .param(&set_at)
                    .trailing(text)
                    .build()
            } else if peer_caps.contains("TB") {
                // Without ETB the *older* topic wins there: charybdis and
                // solanum both compare that way, whatever their TS6
                // description says.
                Line::server(&src)
                    .command("TB")
                    .param(channel)
                    .param(&set_at)
                    .param(set_by)
                    .trailing(text)
                    .build()
            } else {
                return Vec::new();
            }]
        }
        LinkMessage::Smode {
            channel,
            source,
            ts,
            flags,
            args,
        } => {
            let Some(src) = actor(mapper, source) else {
                return Vec::new();
            };
            let ts = if *ts > 0 { *ts } else { channel_ts(channel) };
            let steps = modes_to_ts6(flags, args, mapper);
            if source == "*" {
                return burst_modes(&src, channel, ts, steps, mapper.bursting);
            }
            tmode(&src, channel, ts, steps)
        }
        LinkMessage::Skick {
            channel,
            source,
            target,
            reason,
        } => {
            let (Some(src), Some(dst)) = (actor(mapper, source), mapper.to_ts6(target)) else {
                return Vec::new();
            };
            vec![
                Line::server(&src)
                    .command("KICK")
                    .param(channel)
                    .param(&dst)
                    .trailing(reason)
                    .build(),
            ]
        }
        LinkMessage::Saway { uid, reason } => match mapper.to_ts6(uid) {
            Some(alias) => {
                let line = Line::server(&alias).command("AWAY");
                vec![match reason {
                    Some(reason) => line.trailing(reason).build(),
                    None => line.build(),
                }]
            }
            None => Vec::new(),
        },
        // `SU` logs out too, but only a configured services server may send
        // it. A user's own `SIGNON` is taken from any.
        LinkMessage::Saccount { uid, account } if account == "*" => mapper.signon(uid),
        LinkMessage::Saccount { uid, account } => match mapper.to_ts6(uid) {
            Some(alias) => vec![login_line(&alias, account)],
            None => Vec::new(),
        },
        LinkMessage::Kill { uid, reason } => match mapper.to_ts6(uid) {
            Some(alias) => vec![
                Line::server(our_sid)
                    .command("KILL")
                    .param(&alias)
                    .trailing(&format!("{our_name} ({reason})"))
                    .build(),
            ],
            None => Vec::new(),
        },
        // Realname changes have no TS6 equivalent; drop them at the bridge.
        LinkMessage::Ssetname { .. } => Vec::new(),
        LinkMessage::Sumode { uid, flags } => match (mapper.to_ts6(uid), shared_umodes(flags)) {
            (Some(alias), flags) if !flags.is_empty() => {
                let mut lines = vec![
                    Line::server(&alias)
                        .command("MODE")
                        .param(&alias)
                        .trailing(&flags)
                        .build(),
                ];
                if mode_steps(&flags, &[], |_, _| false).contains(&(true, 'o', None)) {
                    lines.push(oper_line(&alias));
                }
                lines
            }
            _ => Vec::new(),
        },
        // Only a peer that says it relays knocks takes one (solanum does not).
        LinkMessage::Sknock {
            source, channel, ..
        } => match mapper.to_ts6(source) {
            Some(alias) if peer_caps.contains("KNOCK") => {
                vec![Line::server(&alias).command("KNOCK").param(channel).build()]
            }
            _ => Vec::new(),
        },
        // Message redaction, channel rename and tags-only messages cannot be
        // mapped onto TS6; dropped at the bridge (documented divergence). A
        // multiline message's frame is dropped too: its lines go on as
        // ordinary messages.
        LinkMessage::Sredact { .. }
        | LinkMessage::Srename { .. }
        | LinkMessage::TagMessage { .. }
        | LinkMessage::MultilineStart { .. }
        | LinkMessage::MultilineEnd { .. } => Vec::new(),
        // Only `SIGNON` changes a user name.
        LinkMessage::Schghost {
            uid, user: Some(_), ..
        } => mapper.signon(uid),
        LinkMessage::Schghost { uid, host, .. } => match mapper.to_ts6(uid) {
            // Servers that know EUID take the bare form, and only that one
            // reaches the servers behind them.
            Some(alias) => {
                let line = Line::server(our_sid);
                let line = if peer_caps.contains("EUID") {
                    line.command("CHGHOST")
                } else {
                    line.command("ENCAP").param("*").param("CHGHOST")
                };
                vec![line.param(&alias).param(&ts6_host(host)).build()]
            }
            None => Vec::new(),
        },
        LinkMessage::Swallops { source, text } => {
            let src = sender(mapper, source).unwrap_or_else(|| our_sid.to_owned());
            vec![Line::server(&src).command("WALLOPS").trailing(text).build()]
        }
        LinkMessage::Sinvite {
            source,
            target,
            channel,
        } => match (mapper.to_ts6(source), mapper.to_ts6(target)) {
            (Some(src), Some(tgt)) => vec![
                Line::server(&src)
                    .command("INVITE")
                    .param(&tgt)
                    .param(channel)
                    .param(&channel_ts(channel).to_string())
                    .build(),
            ],
            _ => Vec::new(),
        },
        // Network bans are not bridged into a TS6 network (their KLINE model
        // is per-user-duration ENCAP; mapping ours would be lossy).
        LinkMessage::Sban { .. } | LinkMessage::SbanEnd { .. } => Vec::new(),
        LinkMessage::Sserver {
            name,
            sid,
            uplink,
            description,
        } => vec![
            Line::server(uplink)
                .command("SID")
                .param(name)
                .param("2")
                .param(sid)
                .trailing(description)
                .build(),
        ],
        LinkMessage::Squit { sid, reason } => vec![
            Line::server(our_sid)
                .command("SQUIT")
                .param(sid)
                .trailing(reason)
                .build(),
        ],
        LinkMessage::Ping { token, .. } => vec![
            Line::server(our_sid)
                .command("PING")
                .trailing(token)
                .build(),
        ],
        LinkMessage::Pong { token } => vec![
            Line::server(our_sid)
                .command("PONG")
                .param(our_name)
                .trailing(token)
                .build(),
        ],
        LinkMessage::Error { reason } => {
            vec![Line::bare().command("ERROR").trailing(reason).build()]
        }
        // Handshake-only messages never reach an established link's mailbox.
        LinkMessage::Pass { .. } | LinkMessage::Server { .. } => Vec::new(),
        // RFC 2812 services are a ferrix-protocol extension; a TS6 peer has
        // no equivalent frame (charybdis services link as servers).
        LinkMessage::Service { .. }
        | LinkMessage::ServiceQuit { .. }
        | LinkMessage::NickHold { .. }
        | LinkMessage::AccountSync { .. }
        | LinkMessage::AccountDrop { .. }
        | LinkMessage::KeySync { .. }
        // For the server of the user, which a TS6 server is not: there, `SU`
        // itself has arrived.
        | LinkMessage::Ssu { .. }
        | LinkMessage::KeyMail { .. }
        | LinkMessage::KeyMailData { .. }
        | LinkMessage::KeyMailAck { .. }
        | LinkMessage::KeptMessage { .. }
        | LinkMessage::CallSync { .. }
        | LinkMessage::CallEnd { .. }
        | LinkMessage::CallParticipant { .. }
        | LinkMessage::CallModerate { .. }
        | LinkMessage::CallInvite { .. } => Vec::new(),
    }
}

/// Longest name of an account of services.
const SERVICES_ACCOUNT_BYTES: usize = 64;

/// What the name of an account of ours begins with on a link with services.
/// Atheme refuses it there in the name of an account of its own, and TS6
/// servers in a nick. It is also no upper or lower case of anything: `~` is one
/// of `^` for them, so `~alice` would be `^alice`, which somebody can register.
const OURS: char = '+';

/// The name here of the account `account` on a link to `services` (as in its
/// `[[links]]` block): `<account>@<first of them>`. None of ours has such a
/// name. `None` if it cannot be written that way. Without services, accounts
/// have the same name on both sides.
#[must_use]
pub fn account_here(account: &str, services: &[String]) -> Option<String> {
    let Some(first) = services.first() else {
        return Some(account.to_owned());
    };
    let usable = !account.is_empty()
        && !account.starts_with(OURS)
        && account.len() <= SERVICES_ACCOUNT_BYTES
        && !account
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || "@,*?!:".contains(c));
    usable.then(|| format!("{account}@{}", first.to_ascii_lowercase()))
}

/// The name of our `account` on such a link: that of the services without
/// their server, and `+<account>` for every other one, which the services do
/// not take for theirs. (In front: a TS6 server cuts a long name at its end.)
#[must_use]
pub fn account_there(account: &str, services: &[String]) -> String {
    let Some(first) = services.first() else {
        return account.to_owned();
    };
    match account.rsplit_once('@') {
        Some((name, server)) if server.eq_ignore_ascii_case(first) => name.to_owned(),
        _ => format!("{OURS}{account}"),
    }
}

impl Ts6In {
    /// The same with the accounts named as here ([`account_here`]).
    #[must_use]
    pub fn with_accounts_here(mut self, services: &[String]) -> Self {
        if let Ts6In::Euid { account, .. }
        | Ts6In::Login { account, .. }
        | Ts6In::Su { account, .. }
        | Ts6In::Signon { account, .. } = &mut self
        {
            *account = account.take().and_then(|a| account_here(&a, services));
        }
        if services.is_empty() {
            return self;
        }
        match &mut self {
            Ts6In::Bmask { masks, .. } => {
                for mask in masks {
                    account_mask_here(mask, true, services);
                }
            }
            Ts6In::Sjoin { flags, args, .. } | Ts6In::Tmode { flags, args, .. } => {
                for (adding, mask) in list_masks(flags, args, ts6_takes_arg) {
                    account_mask_here(mask, adding, services);
                }
            }
            _ => {}
        }
        self
    }
}

/// `msg` with the accounts named as on the link ([`account_there`]).
#[must_use]
pub fn with_accounts_there(mut msg: LinkMessage, services: &[String]) -> LinkMessage {
    if let LinkMessage::Uid { account, .. } | LinkMessage::Saccount { account, .. } = &mut msg
        && account != "*"
    {
        *account = account_there(account, services);
    }
    if let LinkMessage::Smode { flags, args, .. } = &mut msg
        && !services.is_empty()
    {
        for (adding, mask) in list_masks(flags, args, ferrix_takes_arg) {
            account_mask_there(mask, adding, services);
        }
    }
    msg
}

/// Those of the `args` of the modes `flags` that are masks of a list, and
/// whether each is added.
fn list_masks<'a>(
    flags: &str,
    args: &'a mut [String],
    takes_arg: fn(bool, char) -> bool,
) -> Vec<(bool, &'a mut String)> {
    let mut letters = Vec::new();
    let mut adding = true;
    for c in flags.chars() {
        match c {
            '+' | '-' => adding = c == '+',
            c if takes_arg(adding, c) => letters.push((adding, c)),
            _ => {}
        }
    }
    args.iter_mut()
        .zip(letters)
        .filter(|(_, (_, letter))| matches!(letter, 'b' | 'e' | 'I' | 'q'))
        .map(|(arg, (adding, _))| (adding, arg))
        .collect()
}

/// `$a:<account>` as it is written there, with the account named as here. The
/// name can have wildcards; `*` alone is everybody with an account.
///
/// Wildcards for ours alone cannot be written here: `al*` is also for
/// `alice@<services>`. So such a mask is not taken over, like those of a kind
/// we do not have. It can be removed, as it may be one of ours. But `*` is none
/// of these: here that is everybody with an account.
fn account_mask_here(mask: &mut String, adding: bool, services: &[String]) {
    let (Some(account), Some(first)) = (mask.strip_prefix("$a:"), services.first()) else {
        return;
    };
    // What follows a `$` is no part of it, see `mask_to_ferrix`.
    let account = account.split('$').next().unwrap_or(account);
    *mask = match account.strip_prefix(OURS) {
        Some("*") => "$".to_owned(),
        Some(ours) if adding && ours.contains(['*', '?']) => "$".to_owned(),
        Some(ours) => format!("$a:{ours}"),
        None if matches!(account, "" | "*") => return,
        None => format!("$a:{account}@{}", first.to_ascii_lowercase()),
    };
}

/// The inverse, for `~a:<account>` as we write it, also in a mute or with an
/// end.
///
/// A mask for accounts of the services that would match ours there, too, as
/// `*@<services>`, is not sent: an exception would let everybody in.
fn account_mask_there(mask: &mut String, adding: bool, services: &[String]) {
    let inner = crate::timedban::mask(mask);
    let inner = inner.strip_prefix(MUTE_PREFIX).unwrap_or(inner);
    let Some(account) = inner
        .strip_prefix("~a:")
        .filter(|a| !matches!(*a, "" | "*"))
    else {
        return;
    };
    let there = account_there(account, services);
    let theirs = !there.ends_with(account);
    let everybody = there == "*" || there.starts_with(OURS);
    // (One like `$a:*x` can be from there, and then be removed from here.)
    if theirs && (everybody || adding && there.starts_with(['*', '?', '$'])) {
        mask.clear();
        return;
    }
    mask.truncate(mask.len() - account.len());
    mask.push_str(&there);
}

/// `:<uid> ENCAP * LOGIN <account>`, which any server may relay for its user.
fn login_line(alias: &str, account: &str) -> Bytes {
    Line::server(alias)
        .command("ENCAP")
        .param("*")
        .param("LOGIN")
        .param(account)
        .build()
}

/// `:<uid> ENCAP * OPER <name>`: solanum's `WHOIS` shows a remote operator
/// only once it has a name for them. This form carries no solanum privilege
/// set, which our operators do not have; the name says where they are one.
fn oper_line(alias: &str) -> Bytes {
    Line::server(alias)
        .command("ENCAP")
        .param("*")
        .param("OPER")
        .param("ferrixd")
        .build()
}

/// Most mode arguments solanum takes from one line (`MAXMODEPARAMSSERV`).
const TMODE_ARGS: usize = 10;

/// `TMODE` for `steps`, in as many lines as they need.
fn tmode(src: &str, channel: &str, ts: u64, steps: Vec<ModeStep>) -> Vec<Bytes> {
    let ts = ts.to_string();
    let line = |steps: Vec<ModeStep>| {
        let (flags, args) = join_steps(steps);
        let mut line = Line::server(src)
            .command("TMODE")
            .param(&ts)
            .param(channel)
            .param(&flags);
        for arg in &args {
            line = line.param(arg);
        }
        line.build()
    };
    let head = line(Vec::new()).len();
    let mut lines = Vec::new();
    let mut now: Vec<ModeStep> = Vec::new();
    let (mut bytes, mut args) = (head, 0);
    for step in steps {
        let takes = usize::from(step.2.is_some());
        // Sign, letter, space and argument.
        let size = 3 + step.2.as_ref().map_or(0, String::len);
        if !now.is_empty() && (bytes + size > TS6_LINE_BYTES || args + takes > TMODE_ARGS) {
            lines.push(line(std::mem::take(&mut now)));
            (bytes, args) = (head, 0);
        }
        bytes += size;
        args += takes;
        now.push(step);
    }
    if !now.is_empty() {
        lines.push(line(now));
    }
    lines
}

/// The state of a channel, for a peer to *merge* with its own (a `TMODE`
/// would replace a key or limit instead): flags, key and limit in an `SJOIN`
/// without members, lists as `BMASK`.
fn burst_modes(
    src: &str,
    channel: &str,
    ts: u64,
    steps: Vec<ModeStep>,
    bursting: bool,
) -> Vec<Bytes> {
    let ts_param = ts.to_string();
    let mut lines = Vec::new();
    let (mut simple, mut lists, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    for step in steps {
        match step {
            (true, 'b' | 'e' | 'I' | 'q', _) => lists.push(step),
            (true, 'o' | 'v', _) => rest.push(step),
            (true, ..) => simple.push(step),
            // Our burst does not take anything away from the peer's side.
            (false, ..) if bursting => {}
            (false, ..) => rest.push(step),
        }
    }
    // Flags first: solanum's SJOIN loses a flag that follows a mode with an
    // argument (`+kn key` sets no `n`).
    simple.sort_by_key(|(_, _, arg)| arg.is_some());
    if !simple.is_empty() {
        let (flags, args) = join_steps(simple);
        let mut line = Line::server(src)
            .command("SJOIN")
            .param(&ts_param)
            .param(channel)
            .param(&flags);
        for arg in &args {
            line = line.param(arg);
        }
        lines.push(line.trailing("").build());
    }
    for letter in ['b', 'q', 'e', 'I'] {
        // An empty one, less its CRLF, is what every line costs.
        let head = bmask(src, &ts_param, channel, letter, "").len() - 2;
        let room = TS6_LINE_BYTES.saturating_sub(head);
        let mut masks = String::new();
        for mask in lists
            .iter()
            .filter(|(_, l, _)| *l == letter)
            .filter_map(|(_, _, arg)| arg.as_deref())
        {
            if !masks.is_empty() && masks.len() + 1 + mask.len() > room {
                lines.push(bmask(src, &ts_param, channel, letter, &masks));
                masks.clear();
            }
            if !masks.is_empty() {
                masks.push(' ');
            }
            masks.push_str(mask);
        }
        if !masks.is_empty() {
            lines.push(bmask(src, &ts_param, channel, letter, &masks));
        }
    }
    lines.extend(tmode(src, channel, ts, rest));
    lines
}

fn bmask(src: &str, ts: &str, channel: &str, letter: char, masks: &str) -> Bytes {
    Line::server(src)
        .command("BMASK")
        .param(ts)
        .param(channel)
        .param(&letter.to_string())
        .trailing(masks)
        .build()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn parse_line(line: &str) -> Ts6In {
        parse_ts6(&Message::parse(line.as_bytes()).unwrap())
    }

    /// What services call an account and what this network calls it differ on
    /// a link with `services`, so that neither side's `alice` is the other's.
    #[test]
    fn accounts_of_services_have_names_of_their_own() {
        let services = ["Services.Test".to_owned(), "other.test".to_owned()];
        let here = |name: &str| account_here(name, &services);
        let there = |name: &str| account_there(name, &services);
        assert_eq!(here("Ali").as_deref(), Some("Ali@services.test"));
        assert_eq!(there("Ali@services.test"), "Ali");
        for ours in ["Ali", "~Ali", "Ali@elsewhere.test", "Ali@other.test"] {
            assert_eq!(there(ours), format!("+{ours}"));
        }
        // solanum compares names with the casemapping `rfc1459`: no account of
        // the services may be equal to one of ours there.
        let rfc1459 = crate::casemap::CaseMapping::Rfc1459;
        for theirs in ["^ali", "~ali"] {
            assert!(here(theirs).is_some());
            assert_ne!(rfc1459.fold(&there("Ali")), rfc1459.fold(theirs));
        }
        // Nothing that could be read as another name, a mask or a list.
        for bad in [
            "", "+a", "a b", "a@b", "a,b", "*", "a?", "a!b", "a:b", "a\u{1}",
        ] {
            assert_eq!(here(bad), None, "{bad:?}");
        }
        assert_eq!(here(&"a".repeat(65)), None);
        // Without services, both sides have the same names.
        assert_eq!(account_here("Ali", &[]).as_deref(), Some("Ali"));
        assert_eq!(account_there("Ali", &[]), "Ali");
        // A login under a name that cannot be written is none.
        let su = Ts6In::Su {
            source: "00S".into(),
            uid: "1AA000001".into(),
            account: Some("a@b".into()),
        };
        assert!(matches!(
            su.with_accounts_here(&services),
            Ts6In::Su { account: None, .. }
        ));
        // A logout stays one.
        let out = LinkMessage::Saccount {
            uid: "1".into(),
            account: "*".into(),
        };
        assert_eq!(with_accounts_there(out.clone(), &services), out);
    }

    /// A ban on an account means the same account on both sides.
    #[test]
    fn account_masks_have_the_names_of_their_side() {
        let services = ["Services.Test".to_owned()];
        let tmode = |flags: &str, args: &[&str]| Ts6In::Tmode {
            source: "00S".into(),
            ts: 1,
            channel: "#c".into(),
            flags: flags.into(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
        };
        // (A key that looks like a mask is a key.)
        let there = ["$a:k", "$a:ali", "$a:+ali", "$a:*", "$a:al*", "*!*@h"];
        let here = [
            "$a:k",
            "$a:ali@services.test",
            "$a:ali",
            "$a:*",
            "$a:al*@services.test",
            "*!*@h",
        ];
        assert_eq!(
            tmode("+kbq-e+Ib", &there).with_accounts_here(&services),
            tmode("+kbq-e+Ib", &here)
        );
        assert_eq!(
            tmode("+b", &["$a:ali$#over"]).with_accounts_here(&services),
            tmode("+b", &["$a:ali@services.test"])
        );
        // Wildcards for ours alone would match those of the services, too.
        for letter in ['b', 'e', 'I', 'q'] {
            let here = |sign: char, mask: &str| {
                let modes = tmode(&format!("{sign}{letter}"), &[mask]);
                let Ts6In::Tmode { flags, args, .. } = modes.with_accounts_here(&services) else {
                    unreachable!()
                };
                modes_to_ferrix(&flags, &args, &UidMapper::default()).1
            };
            assert!(here('+', "$a:+al*").is_empty());
            assert!(here('-', "$a:+al*")[0].ends_with("~a:al*"));
            // All of ours are not everybody with an account.
            assert!(here('+', "$a:+*").is_empty());
            assert!(here('-', "$a:+*").is_empty());
        }
        assert_eq!(
            tmode("+b", &["$a:ali"]).with_accounts_here(&[]),
            tmode("+b", &["$a:ali"])
        );
        for (ours, theirs) in [
            ("~a:ali@services.test", "~a:ali"),
            ("~a:ali", "~a:+ali"),
            ("~a:al*", "~a:+al*"),
            ("~a:*", "~a:*"),
            ("~m:~a:ali", "~m:~a:+ali"),
            (
                "~t:2027-01-31T18:00:00Z:~a:ali@services.test",
                "~t:2027-01-31T18:00:00Z:~a:ali",
            ),
            (
                "~t:2027-01-31T18:00:00Z:~m:~a:ali",
                "~t:2027-01-31T18:00:00Z:~m:~a:+ali",
            ),
            ("*!*@h", "*!*@h"),
            ("~a:al*@services.test", "~a:al*"),
            // These would match ours, too.
            ("~a:*@services.test", ""),
            ("~a:?l*@services.test", ""),
            ("~a:+al*@services.test", ""),
            ("~a:^al*@services.test", "~a:^al*"),
            ("~m:~a:*@services.test", ""),
        ] {
            let mut mask = ours.to_owned();
            account_mask_there(&mut mask, true, &services);
            assert_eq!(mask, theirs);
        }
        // To remove one must not remove what is for everybody there.
        for (ours, theirs) in [
            ("~a:*@services.test", ""),
            ("~a:+al*@services.test", ""),
            ("~a:*ice@services.test", "~a:*ice"),
        ] {
            let mut mask = ours.to_owned();
            account_mask_there(&mut mask, false, &services);
            assert_eq!(mask, theirs);
        }
        let everybody = LinkMessage::Smode {
            source: "1AA".into(),
            ts: 1,
            channel: "#c".into(),
            flags: "+Ie".into(),
            args: vec!["~a:*@services.test".into(), "~a:al*@services.test".into()],
        };
        let LinkMessage::Smode { flags, args, .. } = with_accounts_there(everybody, &services)
        else {
            unreachable!()
        };
        let sent = modes_to_ts6(&flags, &args, &mut UidMapper::default());
        assert_eq!(sent, [(true, 'e', Some("$a:al*".to_owned()))]);
    }

    #[test]
    fn local_channels_are_recognised_as_they_would_be_written() {
        for (line, local) in [
            (":1AAAAAAAB KICK &ops 1AAAAAAAC :bye", true),
            (":1AAAAAAAB PART ::&ops", true),
            (":1AAAAAAAB PART #a,&ops", true),
            (":1AAAAAAAB PART #a :&bye", false),
        ] {
            assert_eq!(parse_line(line).names_local_channel(), local, "{line}");
        }
    }

    /// A plugin can change any number of modes at once.
    #[test]
    fn tmode_is_split_to_what_solanum_reads() {
        for (count, width) in [(25, 10), (12, 90)] {
            let masks: Vec<String> = (0..count).map(|i| format!("{i:0width$}!*@*")).collect();
            let steps = masks.iter().map(|m| (true, 'b', Some(m.clone())));
            let mut seen = Vec::new();
            for line in tmode("1AA", "#c", 5, steps.collect()) {
                assert!(line.len() <= 512, "{} bytes", line.len());
                let line = String::from_utf8(line.to_vec()).unwrap();
                let params: Vec<&str> = line.trim_end().split(' ').skip(2).collect();
                assert!(params.len() - 3 <= 10, "{line}");
                assert_eq!(params[2], format!("+{}", "b".repeat(params.len() - 3)));
                seen.extend(params[3..].iter().map(|m| (*m).to_owned()));
            }
            assert_eq!(seen, masks);
        }
        assert!(tmode("1AA", "#c", 5, Vec::new()).is_empty());
    }

    #[test]
    fn sid_and_uid_shapes() {
        assert!(valid_sid("1AA"));
        assert!(valid_sid("0X9"));
        assert!(!valid_sid("AAA")); // must start with a digit
        assert!(!valid_sid("1aa"));
        assert!(!valid_sid("1AAA"));
        assert!(valid_uid("1AAAAAAAB"));
        assert!(valid_uid("42XA0B3CZ"));
        assert!(!valid_uid("1AA17")); // a ferrix UID is not TS6-shaped
        assert!(!valid_uid("1AAaaaaaa"));
        assert!(!valid_uid("12\u{37d}AAAAA")); // nine bytes, cut inside a letter
    }

    #[test]
    fn mapper_allocates_stable_aliases_and_reverses() {
        let mut m = UidMapper::default();
        let a = m.to_ts6("1AA7").unwrap();
        assert!(valid_uid(&a));
        assert!(a.starts_with("1AA"), "the alias keeps the origin SID");
        assert_eq!(m.to_ts6("1AA7").unwrap(), a, "aliases are stable");
        assert_ne!(m.to_ts6("1AA8").unwrap(), a, "aliases are distinct");
        assert_eq!(m.to_ferrix(&a), "1AA7", "alias maps back");
        // TS6-native UIDs pass through both ways.
        assert_eq!(m.to_ts6("9ZZAAAAAA").unwrap(), "9ZZAAAAAA");
        assert_eq!(m.to_ferrix("9ZZAAAAAA"), "9ZZAAAAAA");
        // A non-TS6 SID cannot be represented.
        assert_eq!(m.to_ts6("locals"), None);
    }

    #[test]
    fn parses_handshake_lines() {
        assert_eq!(
            parse_line("PASS linkpw TS 6 :42X"),
            Ts6In::Pass {
                password: "linkpw".into(),
                sid: "42X".into()
            }
        );
        assert_eq!(
            parse_line("CAPAB :QS EX IE EUID ENCAP TB"),
            Ts6In::Capab {
                caps: ["QS", "EX", "IE", "EUID", "ENCAP", "TB"]
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect()
            }
        );
        assert_eq!(
            parse_line("SERVER irc.solanum.example 1 :Solanum test"),
            Ts6In::Server {
                name: "irc.solanum.example".into(),
                description: "Solanum test".into()
            }
        );
        assert_eq!(
            parse_line("SVINFO 6 6 0 :1750000000"),
            Ts6In::Svinfo { max: 6, min: 6 }
        );
    }

    #[test]
    fn parses_burst_and_traffic() {
        assert_eq!(
            parse_line(
                ":42X EUID alice 1 1748000000 +i ~alice host.example 10.0.0.1 42XAAAAAB real.example alice :Alice"
            ),
            Ts6In::Euid {
                sid: Some("42X".into()),
                uid: "42XAAAAAB".into(),
                nick: "alice".into(),
                user: "~alice".into(),
                host: "host.example".into(),
                account: Some("alice".into()),
                realname: "Alice".into(),
                umodes: "+i".into(),
            }
        );
        assert_eq!(
            parse_line(":42X UID bob 1 1748000000 +i ~bob h.example 10.0.0.2 42XAAAAAC :Bob"),
            Ts6In::Euid {
                sid: Some("42X".into()),
                uid: "42XAAAAAC".into(),
                nick: "bob".into(),
                user: "~bob".into(),
                host: "h.example".into(),
                account: None,
                realname: "Bob".into(),
                umodes: "+i".into(),
            }
        );
        assert_eq!(
            parse_line(":42X SJOIN 1748000001 #chat +nt :@42XAAAAAB +42XAAAAAC 42XAAAAAD"),
            Ts6In::Sjoin {
                channel: "#chat".into(),
                ts: 1_748_000_001,
                members: vec![
                    (
                        "42XAAAAAB".into(),
                        MemberPrefix {
                            op: true,
                            voice: false
                        }
                    ),
                    (
                        "42XAAAAAC".into(),
                        MemberPrefix {
                            op: false,
                            voice: true
                        }
                    ),
                    ("42XAAAAAD".into(), MemberPrefix::default()),
                ],
                flags: "+nt".into(),
                args: Vec::new(),
            }
        );
        assert_eq!(
            parse_line(":42X SJOIN 1748000001 #keyed +ntk sekrit :42XAAAAAB"),
            Ts6In::Sjoin {
                channel: "#keyed".into(),
                ts: 1_748_000_001,
                members: vec![("42XAAAAAB".into(), MemberPrefix::default())],
                flags: "+ntk".into(),
                args: vec!["sekrit".into()],
            }
        );
        assert_eq!(
            parse_line(":42XAAAAAB PRIVMSG #chat :hello from ts6"),
            Ts6In::Msg {
                source: "42XAAAAAB".into(),
                target: "#chat".into(),
                notice: false,
                text: "hello from ts6".into(),
            }
        );
        assert_eq!(
            parse_line(":42XAAAAAB TMODE 1748000001 #chat +o 42XAAAAAC"),
            Ts6In::Tmode {
                source: "42XAAAAAB".into(),
                channel: "#chat".into(),
                ts: 1_748_000_001,
                flags: "+o".into(),
                args: vec!["42XAAAAAC".into()],
            }
        );
        assert_eq!(
            parse_line(":42X TB #chat 1748000002 alice :welcome"),
            Ts6In::Tb {
                channel: "#chat".into(),
                set_at: 1_748_000_002,
                set_by: "alice".into(),
                text: "welcome".into(),
            }
        );
        assert_eq!(
            parse_line(":42XAAAAAB ENCAP * LOGIN alice"),
            Ts6In::Login {
                uid: "42XAAAAAB".into(),
                account: Some("alice".into()),
            }
        );
        assert_eq!(
            parse_line(":42X ENCAP * SU 42XAAAAAB :"),
            Ts6In::Su {
                source: "42X".into(),
                uid: "42XAAAAAB".into(),
                account: None,
            }
        );
        assert_eq!(
            parse_line("PING :irc.solanum.example"),
            Ts6In::Ping {
                origin: "irc.solanum.example".into()
            }
        );
        assert_eq!(
            parse_line(":42XAAAAAB MODE 42XAAAAAB :+w"),
            Ts6In::Umode {
                uid: "42XAAAAAB".into(),
                flags: "+w".into()
            }
        );
    }

    #[test]
    fn modes_translate_both_ways() {
        let mut mapper = UidMapper::default();
        let v = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        // TS6 `-k *` drops the placeholder on the way in…
        assert_eq!(
            modes_to_ferrix("-k+o", &v(&["*", "42XAAAAAB"]), &mapper),
            ("-k+o".to_owned(), v(&["42XAAAAAB"]))
        );
        // …and ferrix `-k` (bare) gains one on the way out.
        assert_eq!(
            join_steps(modes_to_ts6("-k", &[], &mut mapper)),
            ("-k".to_owned(), v(&["*"]))
        );
        // Modes we do not have go with their arguments; the rest keep theirs.
        assert_eq!(
            modes_to_ferrix(
                "+zqfjlb-qr",
                &v(&["*!*@quiet", "#over", "5:3", "9", "*!*@bad", "*!*@quiet"]),
                &mapper
            ),
            (
                "+blb-b".to_owned(),
                v(&["~m:*!*@quiet", "9", "*!*@bad", "~m:*!*@quiet"])
            )
        );
        assert_eq!(modes_to_ferrix("+z", &[], &mapper), (String::new(), vec![]));
        // Our +q and +a are not theirs.
        assert_eq!(
            join_steps(modes_to_ts6("+qms", &[], &mut mapper)),
            ("+ms".to_owned(), vec![])
        );
        // Mutes are quiets there; `+e ~m:` has no counterpart.
        assert_eq!(
            join_steps(modes_to_ts6(
                "+bbeC-b",
                &v(&["~m:*!*@h", "~m:~a:eve", "~m:*!*@x", "~m:*!*@h"]),
                &mut mapper
            )),
            ("+qqC-q".to_owned(), v(&["*!*@h", "$a:eve", "*!*@h"]))
        );
        assert_eq!(
            modes_to_ferrix("+qqC", &v(&["$a:eve", "$j:#x"]), &mapper),
            ("+bC".to_owned(), v(&["~m:~a:eve"]))
        );
    }

    #[test]
    fn masks_translate_both_ways() {
        assert_eq!(mask_to_ts6("~a:eve").unwrap(), "$a:eve");
        assert_eq!(mask_to_ferrix("$a:eve").unwrap(), "~a:eve");
        assert_eq!(mask_to_ferrix("*!*@h$#over").unwrap(), "*!*@h");
        assert_eq!(mask_to_ferrix("$j:#chan"), None);
        assert_eq!(mask_to_ferrix("$a"), None);
        assert_eq!(mask_to_ts6(":x!*@*"), None);
        assert_eq!(mask_to_ts6("a$b!*@*").unwrap(), "a?b!*@*");
    }

    #[test]
    fn a_user_fits_what_a_ts6_server_accepts() {
        assert_eq!(ts6_user("~abcdefghij"), "~abcdefghi");
        assert_eq!(ts6_user("+é"), "user");
        assert_eq!(ts6_host("::1"), "0::1");
        assert_eq!(ts6_host("a_b.example"), "a-b.example");
        assert_eq!(ts6_host(&"h".repeat(80)).len(), 63);
    }

    #[test]
    fn a_burst_merges_instead_of_overwriting() {
        let v = |lines: Vec<Bytes>| {
            lines
                .iter()
                .map(|l| String::from_utf8_lossy(l).trim_end().to_owned())
                .collect::<Vec<_>>()
        };
        let step = |a, c, s: &str| (a, c, (!s.is_empty()).then(|| s.to_owned()));
        let steps = vec![
            step(true, 'k', "key"),
            step(true, 's', ""),
            step(false, 'n', ""),
            step(true, 'b', "*!*@a"),
            step(true, 'b', "*!*@b"),
            step(true, 'e', "*!*@c"),
            step(true, 'q', "*!*@d"),
        ];
        let merged = [
            ":1AA SJOIN 5 #c +sk key :",
            ":1AA BMASK 5 #c b :*!*@a *!*@b",
            ":1AA BMASK 5 #c q :*!*@d",
            ":1AA BMASK 5 #c e :*!*@c",
        ];
        assert_eq!(v(burst_modes("1AA", "#c", 5, steps.clone(), true)), merged);
        // Later, a cleared mode is news about a channel only we had.
        let mut later = merged.map(str::to_owned).to_vec();
        later.push(":1AA TMODE 5 #c -n".to_owned());
        assert_eq!(v(burst_modes("1AA", "#c", 5, steps, false)), later);

        let long: Vec<ModeStep> = (0..12)
            .map(|i| step(true, 'b', &format!("{}!*@{i}", "x".repeat(90))))
            .collect();
        let lines = burst_modes("1AA", "#c", 5, long, true);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.len() <= 512));
    }

    #[test]
    fn parses_the_frames_solanum_adds() {
        assert_eq!(
            parse_line(":42X BMASK 5 #c b :*!*@a $a:x"),
            Ts6In::Bmask {
                source: "42X".into(),
                channel: "#c".into(),
                ts: 5,
                letter: 'b',
                masks: vec!["*!*@a".into(), "$a:x".into()],
            }
        );
        assert_eq!(
            parse_line(":42XAAAAAB SIGNON bob ~bob h.example 9 0"),
            Ts6In::Signon {
                uid: "42XAAAAAB".into(),
                nick: "bob".into(),
                user: "~bob".into(),
                host: "h.example".into(),
                account: None,
            }
        );
        assert_eq!(
            parse_line(":42XAAAAAB JOIN 0"),
            Ts6In::PartAll {
                uid: "42XAAAAAB".into()
            }
        );
        assert_eq!(
            parse_line(":42XAAAAAB AWAY :"),
            Ts6In::Away {
                uid: "42XAAAAAB".into(),
                reason: None
            }
        );
        assert_eq!(
            parse_line(":42X TOPIC #c bob 7 :hi"),
            Ts6In::Topic {
                source: "42X".into(),
                channel: "#c".into(),
                set: Some(("bob".into(), 7)),
                text: "hi".into(),
            }
        );
        assert_eq!(
            parse_line(":42X ETB 5 #c 7 bob :hi"),
            Ts6In::Tb {
                channel: "#c".into(),
                set_at: 7,
                set_by: "bob".into(),
                text: "hi".into(),
            }
        );
    }
}
