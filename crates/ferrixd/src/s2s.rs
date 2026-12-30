//! Server-to-server (S2S) linking protocol.
//!
//! A modern, TLS-authenticated link protocol with logical (Lamport) clocks
//! rather than the legacy TS6 wall-clock scheme. This module defines the link
//! message grammar, a monotonic [`Lamport`] clock, and the authenticated
//! [`handshake`] that both ends run before bursting state.
//!
//! The wire format reuses the IRC line grammar (parsed by [`ferrix_protocol`]),
//! so a link is just another framed connection. Trust rests on **mutual TLS
//! certificate fingerprints** (pinned in config) plus a shared `PASS` token —
//! never a plaintext password over an unauthenticated channel.
//!
//! State synchronisation (user/channel burst, cross-server message relay, split
//! handling) builds on this foundation; see [`crate::link`] for the transport
//! and [`crate::state`] for how inbound frames are applied.

use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use ferrix_protocol::{Command, Message};
use subtle::ConstantTimeEq;

/// Compare two link `PASS` tokens in constant time (independent of how many
/// leading bytes match), so a peer that has already cleared certificate-
/// fingerprint pinning cannot learn the token via a timing side-channel.
#[must_use]
pub fn tokens_match(a: &str, b: &str) -> bool {
    a.as_bytes().ct_eq(b.as_bytes()).into()
}

use crate::wire::Line;

/// A monotonic Lamport logical clock for ordering link events without relying on
/// synchronised wall clocks.
#[derive(Debug, Default)]
pub struct Lamport(AtomicU64);

impl Lamport {
    /// Advance for a local event and return the new time.
    pub fn tick(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Merge a timestamp received from a peer: the clock jumps past it.
    pub fn observe(&self, peer: u64) -> u64 {
        let mut current = self.0.load(Ordering::Relaxed);
        loop {
            let next = current.max(peer) + 1;
            match self
                .0
                .compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return next,
                Err(actual) => current = actual,
            }
        }
    }

    /// The current time without advancing.
    #[must_use]
    pub fn now(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// A message exchanged over an S2S link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkMessage {
    /// `PASS <token>` — link authentication token (in addition to mTLS).
    Pass { token: String },
    /// `SERVER <name> <sid> :<description>` — introduce a server.
    Server {
        name: String,
        sid: String,
        description: String,
    },
    /// `SSERVER <name> <sid> <uplink> :<description>` — introduce a server
    /// elsewhere in the network (behind the announcing peer). `uplink` is the
    /// SID of the server it is connected to (its tree parent). Propagating the
    /// full topology lets every server detect a link that would close a cycle
    /// and refuse it ("server already exists").
    Sserver {
        name: String,
        sid: String,
        uplink: String,
        description: String,
    },
    /// `PING <token>` — keepalive.
    ///
    /// The message tag `topic-ts` on the one that ends a burst says that the
    /// sender's `STOPIC`s say how old their channel is (since 1.17).
    Ping { token: String, topic_ts: bool },
    /// `PONG <token>` — keepalive reply.
    Pong { token: String },
    /// `UID <sid> <uid> <lamport> <nick> <user> <host> <account> :<realname>` —
    /// introduce a remote user.
    Uid {
        sid: String,
        uid: String,
        lamport: u64,
        nick: String,
        user: String,
        host: String,
        account: String,
        realname: String,
    },
    /// `NICK <uid> <newnick>` — a remote user changed nickname.
    Nick { uid: String, nick: String },
    /// `QUIT <uid> :<reason>` — a remote user has disconnected.
    Quit { uid: String, reason: String },
    /// `SMSG <source> <target> <P|N> <msgid|*> <time_ms|*> <tags|*> :<text>` — a
    /// relayed user message. `msgid`/`time_ms` carry the origin server's message
    /// id and send time so every server shows the SAME msgid and `server-time`
    /// (required for cross-server replies/reactions/REDACT); `tags` carries the
    /// sender's client-only (`+`-prefixed) tags. `*` = absent, and the receiver
    /// mints its own where it must.
    UserMessage {
        source: String,
        target: String,
        notice: bool,
        msgid: Option<String>,
        time_ms: Option<u64>,
        tags: Option<String>,
        text: String,
    },
    /// `SJOIN <channel> <uid> <flags> [<ts>]` — a remote user joined a channel.
    /// `flags` carries the member's channel prefix: `o` (op) and/or `v`
    /// (voice), or `-` for none (also used when bursting existing members).
    /// `ts` is the sender's channel-creation timestamp; the older channel wins
    /// a netjoin conflict (TS6 rules — see [`crate::state::Server::remote_join`]).
    /// `0`/absent means "unknown", which never triggers resolution.
    Sjoin {
        channel: String,
        uid: String,
        op: bool,
        voice: bool,
        ts: u64,
    },
    /// `SPART <channel> <uid> :<reason>` — a remote user left a channel.
    Spart {
        channel: String,
        uid: String,
        reason: String,
    },
    /// `SCMSG <source> <channel> <P|N> <msgid|*> <time_ms|*> <tags|*> :<text>` —
    /// a relayed channel message (see [`LinkMessage::UserMessage`] for the
    /// msgid/time/tags semantics).
    ChanMessage {
        source: String,
        channel: String,
        notice: bool,
        msgid: Option<String>,
        time_ms: Option<u64>,
        tags: Option<String>,
        text: String,
    },
    /// `SUMODE <uid> <flags>` — a user's umodes changed (`+i`, `+w`, `+o`, …).
    /// Keeps oper status and invisibility visible network-wide (remote WHOIS,
    /// LUSERS, oper-only visibility checks).
    Sumode { uid: String, flags: String },
    /// `SKNOCK <source> <channel> :<mask>` — someone knocked on an invite-only
    /// channel; delivered to that channel's operators on every server.
    Sknock {
        source: String,
        channel: String,
        mask: String,
    },
    /// `STAGMSG <source> <target> :<tags>` — a relayed tags-only message
    /// (IRCv3 `TAGMSG`). `tags` is the client-only (`+`-prefixed) tag section
    /// without its leading `@`; `target` is a channel display name or a nick.
    /// Since 1.8 the origin's msgid and time may follow:
    /// `STAGMSG <source> <target> <tags> :<msgid> <time_ms>` (older servers
    /// read the tags and ignore the rest), so every server keeps the event
    /// under the same id (a redaction of it then finds every copy).
    TagMessage {
        source: String,
        target: String,
        tags: String,
        origin: Option<(String, u64)>,
    },
    /// `SREDACT <source> <target> <msgid> :<reason>` — a message redaction
    /// (draft/message-redaction). `target` is a channel display name or a nick;
    /// every server deletes the message from its history and tells capable
    /// local clients. The message tag `sealed` names the account that an
    /// encrypted direct message was for: a server that has the message no more
    /// could not tell, and the nick may be somebody else's by now. A server
    /// that does not know the tag ignores it.
    Sredact {
        source: String,
        target: String,
        msgid: String,
        reason: String,
        sealed_for: Option<String>,
    },
    /// `SMULTI +<msgid> <source> <target> <P|N> <time_ms> <tags|*>` — a
    /// `draft/multiline` message starts. Its lines follow as ordinary
    /// `SMSG`/`SCMSG` frames whose msgid is [`batch_line_msgid`] (`msgid`
    /// itself for the first line), so a peer that does not know `SMULTI`
    /// still shows every line; then
    /// [`LinkMessage::MultilineEnd`] closes it. A peer that knows it collects
    /// the lines and delivers, stores and redacts the message as one, under
    /// `msgid`, exactly like a local multiline message.
    MultilineStart {
        msgid: String,
        source: String,
        target: String,
        notice: bool,
        time_ms: u64,
        tags: Option<String>,
    },
    /// `SMULTI -<msgid> <source> <target>` — the multiline message `msgid`
    /// is complete.
    MultilineEnd {
        msgid: String,
        source: String,
        target: String,
    },
    /// `SRENAME <source> <old> <new> :<reason>` — a channel rename
    /// (draft/channel-rename), applied network-wide.
    Srename {
        source: String,
        old: String,
        new: String,
        reason: String,
    },
    /// `STOPIC <channel> <source> <setby> <setat> :<text>` — a channel topic
    /// changed. `source` is the acting user's uid, or `*` when the topic comes
    /// from the server itself (link-up burst). An empty `text` clears the topic.
    /// The message tag `ts` is the creation timestamp of the sender's channel,
    /// as in an `SMODE` (0: an older server, which does not say).
    Stopic {
        ts: u64,
        channel: String,
        source: String,
        set_by: String,
        set_at: u64,
        text: String,
    },
    /// `SMODE <channel> <source> <ts> <flags> [args…]` — a channel mode change.
    /// `source` is the acting user's uid or `*` (burst). Arguments to `o`/`v`
    /// are network UIDs (never nicks, which can differ transiently per server).
    /// `ts` is the sender's channel-creation timestamp: modes from a *younger*
    /// view of the channel are ignored, so a netjoin cannot let the losing side
    /// overwrite the winner's modes. A mode string always starts with `+`/`-`,
    /// so the older 4-param form (no `ts`) is still unambiguous to parse.
    Smode {
        channel: String,
        source: String,
        ts: u64,
        flags: String,
        args: Vec<String>,
    },
    /// `SKICK <channel> <source> <target> :<reason>` — a user was kicked.
    /// `source` is the kicker's uid; `target` is the kicked user's uid.
    Skick {
        channel: String,
        source: String,
        target: String,
        reason: String,
    },
    /// `SAWAY <uid> [:<reason>]` — a user's away state changed. No reason
    /// means the user is back.
    Saway { uid: String, reason: Option<String> },
    /// `SACCOUNT <uid> <account|*>` — a user's login state changed (`*` means
    /// logged out).
    Saccount { uid: String, account: String },
    /// `SSU <sid> <uid> <account|*>` — the services server `sid` logs a user
    /// of another server in or out. It goes to that server only, which looks
    /// whether it trusts these services, and then announces the change with
    /// `SACCOUNT` itself. Added in 1.18; older servers ignore it.
    Ssu {
        sid: String,
        uid: String,
        account: String,
    },
    /// `SSETNAME <uid> :<realname>` — a user changed their real name
    /// (IRCv3 `setname`).
    Ssetname { uid: String, realname: String },
    /// `SCHGHOST <uid> <host> [<user>]` — a user's displayed host changed, and
    /// with it the user name if one is given (ignored before 1.12).
    Schghost {
        uid: String,
        host: String,
        user: Option<String>,
    },
    /// `SWALLOPS <source> :<text>` — an operator broadcast to umode `+w`
    /// users, network-wide. `source` is the sender's display prefix.
    Swallops { source: String, text: String },
    /// `SINVITE <source> <target> <channel>` — a cross-server invitation:
    /// `source` (uid) invites `target` (uid) into `channel`. Applied by the
    /// target's server, which records the pending invite and notifies the
    /// target.
    Sinvite {
        source: String,
        target: String,
        channel: String,
    },
    /// `SBAN <+|-> <mask> <setby> :<reason>` — add or remove a network-wide
    /// ban (G-Line). Applied by every server as a local K-Line.
    Sban {
        add: bool,
        mask: String,
        set_by: String,
        reason: String,
    },
    /// `SBANEND <mask> <set-by> <unix-seconds>` — when the G-Line `set_by`
    /// just set on `mask` ends. Follows its `SBAN`. Added in 1.16; older
    /// peers ignore the unknown verb and keep the ban until the server it
    /// was set on announces its end.
    SbanEnd {
        mask: String,
        set_by: String,
        expires_at: u64,
    },
    /// `KILL <uid> :<reason>` — forcibly remove a user (e.g. nick collision).
    Kill { uid: String, reason: String },
    /// `SVC <sid> <name> <type> :<info>` — an RFC 2812 service registered on
    /// server `sid` (only network-wide services, distribution `*`, are
    /// announced). Added in 1.4; older peers ignore the unknown verb.
    Service {
        sid: String,
        name: String,
        kind: String,
        info: String,
    },
    /// `SVCQUIT <name>` — the service left the network.
    ServiceQuit { name: String },
    /// `SACCT <account> <updated_ms> :<fields>` — a self-managed account was
    /// created or changed (see [`crate::account::AccountRecord`]); last writer
    /// wins by `updated_ms`. Added in 1.4.
    AccountSync {
        account: String,
        updated_ms: u64,
        fields: String,
    },
    /// `SKEY <account> <device> <updated_ms> :<record JSON|*>` — an E2EE
    /// key-directory device was published, consumed or (`*`) removed; last
    /// writer wins. Added in 1.4.
    KeySync {
        account: String,
        device: String,
        updated_ms: u64,
        record: String,
    },
    /// `SKMAIL <id> <time_ms> <account> :<account/device> …` — an encryption
    /// handshake for these devices begins; `SKDATA` lines with its content
    /// follow. Added in 1.17; older peers ignore it.
    KeyMail {
        id: String,
        time_ms: u64,
        sender: String,
        recipients: String,
    },
    /// `SKDATA <id> <+|.> :<base64url>` — the next piece of the content of
    /// a `SKMAIL`; `.` marks the last one.
    KeyMailData {
        id: String,
        last: bool,
        piece: String,
    },
    /// `SKACK <account/device> :<id> …` — the device has these handshakes.
    KeyMailAck { device: String, ids: String },
    /// `SKEPT <msgid> <time_ms> <source mask> <account> <target account>
    /// <flags> :<ciphertext>` — an encrypted direct message for an account
    /// nobody is logged in to: every server keeps it. `flags`: `n` a NOTICE,
    /// `b` from a bot, `-` neither. Added in 1.17; older peers ignore it.
    KeptMessage {
        msgid: String,
        time_ms: u64,
        source: String,
        account: String,
        target: String,
        notice: bool,
        bot: bool,
        sealed: String,
    },
    /// `SACCTDEL <account> <updated_ms> [<created_ms> [<id>]]` — the account
    /// was dropped. Added in 1.4. `of` says which one of that name: when it
    /// was registered, and its id (see [`crate::account::AccountRecord::is_of`]).
    /// Peers before 1.17 ignore these two and do not send them.
    AccountDrop {
        account: String,
        updated_ms: u64,
        of: Option<(u64, Option<u64>)>,
    },
    /// `SNICKHOLD <nick> <secs> <account|*>` — RFC 2811 nick delay: a user
    /// left involuntarily (ping timeout), hold the nick network-wide for
    /// `secs` (capped by each receiver). Added in 1.4; older peers ignore it.
    NickHold {
        nick: String,
        secs: u64,
        account: String,
    },
    /// `SCALL <call-id> <channel> :<state JSON>` — a channel call exists
    /// (started, or burst). Every server mirrors it; each is authoritative
    /// for its own participants (`SCALLP`). Added in 1.5.
    CallSync {
        id: String,
        channel: String,
        state: String,
    },
    /// `SCALLEND <call-id> :<reason>` — a moderator ended a channel call.
    CallEnd { id: String, reason: String },
    /// `SCALLP <call-id> <uid> + :<participant JSON>` — a user of the
    /// sender's subtree joined or changed in a channel call;
    /// `SCALLP <call-id> <uid> - :<reason>` — it left.
    CallParticipant {
        id: String,
        uid: String,
        joined: bool,
        data: String,
    },
    /// `SCALLMOD <call-id> <source> <action> <target-uid|*> <key> <at-ms> :<reason>`
    /// — call moderation (`MUTE`, `UNMUTE`, `KICK`, `BAN`, `UNBAN`); the
    /// target's server applies it, every server records bans with the
    /// moderator's decision time `at-ms`. `source` is the moderator's uid,
    /// or a server's sid for the ban records of a burst.
    CallModerate {
        id: String,
        source: String,
        action: String,
        target: String,
        key: String,
        at: u64,
        reason: String,
    },
    /// `SCALLINV <source-uid> <target-uid> <call-id>` — ring a user on
    /// another server for a channel call; routed towards the target.
    CallInvite {
        source: String,
        target: String,
        id: String,
    },
    /// `SQUIT <sid> :<reason>` — a server has split off.
    Squit { sid: String, reason: String },
    /// `ERROR :<reason>` — fatal link error.
    Error { reason: String },
}

/// The optional identity fields plus body shared by `SMSG`/`SCMSG`:
/// `(msgid, time_ms, client tags, text)`.
type MessageTail = (Option<String>, Option<u64>, Option<String>, String);

/// Encode a member prefix as SJOIN wire flags (`o`, `v`, `ov`, or `-`).
#[must_use]
fn prefix_flags(op: bool, voice: bool) -> String {
    let mut flags = String::new();
    if op {
        flags.push('o');
    }
    if voice {
        flags.push('v');
    }
    if flags.is_empty() {
        flags.push('-');
    }
    flags
}

impl LinkMessage {
    /// Whether this frame concerns a server-local (`&`) channel. Such
    /// channels never cross a link (RFC 2811 §2.2): [`LinkMessage::to_line`]
    /// refuses to serialise these frames, and the link read loop drops them on
    /// arrival — one chokepoint each way, so no propagation path can leak one.
    #[must_use]
    pub fn names_local_channel(&self) -> bool {
        // (`:` too: a parameter loses leading colons when it is written, so
        // `:&name` would go out as `&name`.)
        let local =
            |name: &str| crate::casemap::is_local_channel(name.trim_start_matches(['@', '+', ':']));
        match self {
            LinkMessage::Sjoin { channel, .. }
            | LinkMessage::Spart { channel, .. }
            | LinkMessage::ChanMessage { channel, .. }
            | LinkMessage::Sknock { channel, .. }
            | LinkMessage::Stopic { channel, .. }
            | LinkMessage::Smode { channel, .. }
            | LinkMessage::Skick { channel, .. }
            | LinkMessage::Sinvite { channel, .. }
            | LinkMessage::CallSync { channel, .. } => local(channel),
            LinkMessage::UserMessage { target, .. }
            | LinkMessage::TagMessage { target, .. }
            | LinkMessage::Sredact { target, .. }
            | LinkMessage::MultilineStart { target, .. }
            | LinkMessage::MultilineEnd { target, .. } => local(target),
            LinkMessage::Srename { old, new, .. } => local(old) || local(new),
            _ => false,
        }
    }

    /// Serialize to a wire line (including CRLF). A frame naming a
    /// server-local (`&`) channel serialises to an empty buffer, which
    /// [`crate::state::LinkHandle::send`] discards (see
    /// [`LinkMessage::names_local_channel`]).
    #[must_use]
    pub fn to_line(&self) -> Bytes {
        if self.names_local_channel() {
            return Bytes::new();
        }
        match self {
            LinkMessage::Pass { token } => Line::bare().command("PASS").trailing(token).build(),
            LinkMessage::Server {
                name,
                sid,
                description,
            } => Line::bare()
                .command("SERVER")
                .param(name)
                .param(sid)
                .trailing(description)
                .build(),
            LinkMessage::Sserver {
                name,
                sid,
                uplink,
                description,
            } => Line::bare()
                .command("SSERVER")
                .param(name)
                .param(sid)
                .param(uplink)
                .trailing(description)
                .build(),
            LinkMessage::Ping { token, topic_ts } => Line::bare()
                .command(if *topic_ts { "@topic-ts PING" } else { "PING" })
                .trailing(token)
                .build(),
            LinkMessage::Pong { token } => Line::bare().command("PONG").trailing(token).build(),
            LinkMessage::Uid {
                sid,
                uid,
                lamport,
                nick,
                user,
                host,
                account,
                realname,
            } => Line::bare()
                .command("UID")
                .param(sid)
                .param(uid)
                .param(&lamport.to_string())
                .param(nick)
                .param(user)
                .param(host)
                .param(account)
                .trailing(realname)
                .build(),
            LinkMessage::Nick { uid, nick } => {
                Line::bare().command("NICK").param(uid).param(nick).build()
            }
            LinkMessage::Quit { uid, reason } => Line::bare()
                .command("QUIT")
                .param(uid)
                .trailing(reason)
                .build(),
            LinkMessage::UserMessage {
                source,
                target,
                notice,
                msgid,
                time_ms,
                tags,
                text,
            } => Line::bare()
                .command("SMSG")
                .param(source)
                .param(target)
                .param(if *notice { "N" } else { "P" })
                .param(msgid.as_deref().unwrap_or("*"))
                .param(&time_ms.map_or_else(|| "*".to_owned(), |t| t.to_string()))
                .param(tags.as_deref().unwrap_or("*"))
                .trailing(text)
                .build(),
            LinkMessage::Sjoin {
                channel,
                uid,
                op,
                voice,
                ts,
            } => Line::bare()
                .command("SJOIN")
                .param(channel)
                .param(uid)
                .param(&prefix_flags(*op, *voice))
                .param(&ts.to_string())
                .build(),
            LinkMessage::Stopic {
                ts,
                channel,
                source,
                set_by,
                set_at,
                text,
            } => Line::bare()
                .command(&match ts {
                    0 => "STOPIC".to_owned(),
                    ts => format!("@ts={ts} STOPIC"),
                })
                .param(channel)
                .param(source)
                .param(set_by)
                .param(&set_at.to_string())
                .trailing(text)
                .build(),
            LinkMessage::Smode {
                channel,
                source,
                ts,
                flags,
                args,
            } => {
                let mut line = Line::bare()
                    .command("SMODE")
                    .param(channel)
                    .param(source)
                    .param(&ts.to_string())
                    .param(flags);
                for arg in args {
                    line = line.param(arg);
                }
                line.build()
            }
            LinkMessage::Skick {
                channel,
                source,
                target,
                reason,
            } => Line::bare()
                .command("SKICK")
                .param(channel)
                .param(source)
                .param(target)
                .trailing(reason)
                .build(),
            LinkMessage::Saway { uid, reason } => {
                let line = Line::bare().command("SAWAY").param(uid);
                match reason {
                    Some(reason) => line.trailing(reason).build(),
                    None => line.build(),
                }
            }
            LinkMessage::Saccount { uid, account } => Line::bare()
                .command("SACCOUNT")
                .param(uid)
                .param(account)
                .build(),
            LinkMessage::Ssu { sid, uid, account } => Line::bare()
                .command("SSU")
                .param(sid)
                .param(uid)
                .param(account)
                .build(),
            LinkMessage::Spart {
                channel,
                uid,
                reason,
            } => Line::bare()
                .command("SPART")
                .param(channel)
                .param(uid)
                .trailing(reason)
                .build(),
            LinkMessage::ChanMessage {
                source,
                channel,
                notice,
                msgid,
                time_ms,
                tags,
                text,
            } => Line::bare()
                .command("SCMSG")
                .param(source)
                .param(channel)
                .param(if *notice { "N" } else { "P" })
                .param(msgid.as_deref().unwrap_or("*"))
                .param(&time_ms.map_or_else(|| "*".to_owned(), |t| t.to_string()))
                .param(tags.as_deref().unwrap_or("*"))
                .trailing(text)
                .build(),
            LinkMessage::Sumode { uid, flags } => Line::bare()
                .command("SUMODE")
                .param(uid)
                .param(flags)
                .build(),
            LinkMessage::Sknock {
                source,
                channel,
                mask,
            } => Line::bare()
                .command("SKNOCK")
                .param(source)
                .param(channel)
                .trailing(mask)
                .build(),
            LinkMessage::TagMessage {
                source,
                target,
                tags,
                origin,
            } => {
                let line = Line::bare().command("STAGMSG").param(source).param(target);
                // The tags go in a middle parameter only when they can.
                match origin {
                    Some((msgid, time_ms))
                        if !tags.is_empty() && !tags.starts_with(':') && !tags.contains(' ') =>
                    {
                        line.param(tags)
                            .trailing(&format!("{msgid} {time_ms}"))
                            .build()
                    }
                    _ => line.trailing(tags).build(),
                }
            }
            LinkMessage::MultilineStart {
                msgid,
                source,
                target,
                notice,
                time_ms,
                tags,
            } => Line::bare()
                .command("SMULTI")
                .param(&format!("+{msgid}"))
                .param(source)
                .param(target)
                .param(if *notice { "N" } else { "P" })
                .param(&time_ms.to_string())
                .param(tags.as_deref().unwrap_or("*"))
                .build(),
            LinkMessage::MultilineEnd {
                msgid,
                source,
                target,
            } => Line::bare()
                .command("SMULTI")
                .param(&format!("-{msgid}"))
                .param(source)
                .param(target)
                .build(),
            LinkMessage::Sredact {
                source,
                target,
                msgid,
                reason,
                sealed_for,
            } => Line::bare()
                .command(&match sealed_for {
                    Some(account) => format!(
                        "@sealed={} SREDACT",
                        ferrix_protocol::tags::escape_value(account)
                    ),
                    None => "SREDACT".to_owned(),
                })
                .param(source)
                .param(target)
                .param(msgid)
                .trailing(reason)
                .build(),
            LinkMessage::Srename {
                source,
                old,
                new,
                reason,
            } => Line::bare()
                .command("SRENAME")
                .param(source)
                .param(old)
                .param(new)
                .trailing(reason)
                .build(),
            LinkMessage::Ssetname { uid, realname } => Line::bare()
                .command("SSETNAME")
                .param(uid)
                .trailing(realname)
                .build(),
            LinkMessage::Schghost { uid, host, user } => {
                let mut line = Line::bare().command("SCHGHOST").param(uid).param(host);
                if let Some(user) = user {
                    line = line.param(user);
                }
                line.build()
            }
            LinkMessage::Service {
                sid,
                name,
                kind,
                info,
            } => Line::bare()
                .command("SVC")
                .param(sid)
                .param(name)
                .param(kind)
                .trailing(info)
                .build(),
            LinkMessage::ServiceQuit { name } => {
                Line::bare().command("SVCQUIT").param(name).build()
            }
            LinkMessage::AccountSync {
                account,
                updated_ms,
                fields,
            } => Line::bare()
                .command("SACCT")
                .param(account)
                .param(&updated_ms.to_string())
                .trailing(fields)
                .build(),
            LinkMessage::KeySync {
                account,
                device,
                updated_ms,
                record,
            } => Line::bare()
                .command("SKEY")
                .param(account)
                .param(device)
                .param(&updated_ms.to_string())
                .trailing(record)
                .build(),
            LinkMessage::KeyMail {
                id,
                time_ms,
                sender,
                recipients,
            } => Line::bare()
                .command("SKMAIL")
                .param(id)
                .param(&time_ms.to_string())
                .param(sender)
                .trailing(recipients)
                .build(),
            LinkMessage::KeyMailData { id, last, piece } => Line::bare()
                .command("SKDATA")
                .param(id)
                .param(if *last { "." } else { "+" })
                .trailing(piece)
                .build(),
            LinkMessage::KeyMailAck { device, ids } => Line::bare()
                .command("SKACK")
                .param(device)
                .trailing(ids)
                .build(),
            LinkMessage::KeptMessage {
                msgid,
                time_ms,
                source,
                account,
                target,
                notice,
                bot,
                sealed,
            } => Line::bare()
                .command("SKEPT")
                .param(msgid)
                .param(&time_ms.to_string())
                .param(source)
                .param(account)
                .param(target)
                .param(match (notice, bot) {
                    (true, true) => "nb",
                    (true, false) => "n",
                    (false, true) => "b",
                    (false, false) => "-",
                })
                .trailing(sealed)
                .build(),
            LinkMessage::AccountDrop {
                account,
                updated_ms,
                of,
            } => {
                let mut line = Line::bare()
                    .command("SACCTDEL")
                    .param(account)
                    .param(&updated_ms.to_string());
                if let Some((created_ms, id)) = of {
                    line = line.param(&created_ms.to_string());
                    if let Some(id) = id {
                        line = line.param(&id.to_string());
                    }
                }
                line.build()
            }
            LinkMessage::CallSync { id, channel, state } => Line::bare()
                .command("SCALL")
                .param(id)
                .param(channel)
                .trailing(state)
                .build(),
            LinkMessage::CallEnd { id, reason } => Line::bare()
                .command("SCALLEND")
                .param(id)
                .trailing(reason)
                .build(),
            LinkMessage::CallParticipant {
                id,
                uid,
                joined,
                data,
            } => Line::bare()
                .command("SCALLP")
                .param(id)
                .param(uid)
                .param(if *joined { "+" } else { "-" })
                .trailing(data)
                .build(),
            LinkMessage::CallModerate {
                id,
                source,
                action,
                target,
                key,
                at,
                reason,
            } => Line::bare()
                .command("SCALLMOD")
                .param(id)
                .param(source)
                .param(action)
                .param(target)
                .param(key)
                .param(&at.to_string())
                .trailing(reason)
                .build(),
            LinkMessage::CallInvite { source, target, id } => Line::bare()
                .command("SCALLINV")
                .param(source)
                .param(target)
                .param(id)
                .build(),
            LinkMessage::NickHold {
                nick,
                secs,
                account,
            } => Line::bare()
                .command("SNICKHOLD")
                .param(nick)
                .param(&secs.to_string())
                .param(account)
                .build(),
            LinkMessage::Swallops { source, text } => Line::bare()
                .command("SWALLOPS")
                .param(source)
                .trailing(text)
                .build(),
            LinkMessage::Sinvite {
                source,
                target,
                channel,
            } => Line::bare()
                .command("SINVITE")
                .param(source)
                .param(target)
                .param(channel)
                .build(),
            LinkMessage::Sban {
                add,
                mask,
                set_by,
                reason,
            } => Line::bare()
                .command("SBAN")
                .param(if *add { "+" } else { "-" })
                .param(mask)
                .param(set_by)
                .trailing(reason)
                .build(),
            LinkMessage::SbanEnd {
                mask,
                set_by,
                expires_at,
            } => Line::bare()
                .command("SBANEND")
                .param(mask)
                .param(set_by)
                .param(&expires_at.to_string())
                .build(),
            LinkMessage::Kill { uid, reason } => Line::bare()
                .command("KILL")
                .param(uid)
                .trailing(reason)
                .build(),
            LinkMessage::Squit { sid, reason } => Line::bare()
                .command("SQUIT")
                .param(sid)
                .trailing(reason)
                .build(),
            LinkMessage::Error { reason } => Line::bare().command("ERROR").trailing(reason).build(),
        }
    }

    /// Parse the `[<msgid> <time> <tags>] :<text>` tail shared by `SMSG` and
    /// `SCMSG`, across the three wire generations (4, 6, or 7 params). `*`
    /// stands for an absent value.
    fn parse_message_tail(p: &[&str]) -> Option<MessageTail> {
        let star = |v: &str| (v != "*").then(|| v.to_owned());
        match p.len() {
            0..=4 => Some((None, None, None, (*p.get(3)?).to_owned())),
            5..=6 => Some((
                star(p.get(3)?),
                p.get(4)?.parse().ok(),
                None,
                (*p.get(5)?).to_owned(),
            )),
            _ => Some((
                star(p.get(3)?),
                p.get(4)?.parse().ok(),
                star(p.get(5)?).and_then(|tags| message_tags(&tags)),
                (*p.get(6)?).to_owned(),
            )),
        }
    }

    /// Parse from a decoded [`Message`].
    #[must_use]
    pub fn from_message(msg: &Message<'_>) -> Option<LinkMessage> {
        let Command::Named(name) = msg.command else {
            return None;
        };
        let p = msg.params.as_slice();
        let s = |i: usize| p.get(i).map(|v| (*v).to_owned());
        match name.to_ascii_uppercase().as_str() {
            "PASS" => Some(LinkMessage::Pass { token: s(0)? }),
            "SERVER" => Some(LinkMessage::Server {
                name: s(0)?,
                sid: s(1)?,
                description: s(2)?,
            }),
            "SSERVER" => Some(LinkMessage::Sserver {
                name: s(0)?,
                sid: s(1)?,
                uplink: s(2)?,
                description: s(3)?,
            }),
            "PING" => Some(LinkMessage::Ping {
                token: s(0)?,
                topic_ts: msg.tags.iter().any(|tag| tag.key == "topic-ts"),
            }),
            "PONG" => Some(LinkMessage::Pong { token: s(0)? }),
            "UID" => Some(LinkMessage::Uid {
                sid: s(0)?,
                uid: s(1)?,
                lamport: p.get(2)?.parse().ok()?,
                nick: s(3)?,
                user: s(4)?,
                host: s(5)?,
                account: s(6)?,
                realname: s(7)?,
            }),
            "NICK" => Some(LinkMessage::Nick {
                uid: s(0)?,
                nick: s(1)?,
            }),
            "QUIT" => Some(LinkMessage::Quit {
                uid: s(0)?,
                reason: s(1)?,
            }),
            // SMSG/SCMSG grew over time: 4 params (text only) → 6 (origin msgid
            // + send time) → 7 (client-only tags). All three forms are parsed so
            // a mixed-version network keeps working.
            "SMSG" => {
                let (msgid, time_ms, tags, text) = Self::parse_message_tail(p)?;
                Some(LinkMessage::UserMessage {
                    source: s(0)?,
                    target: s(1)?,
                    notice: p.get(2).is_some_and(|f| f.eq_ignore_ascii_case("N")),
                    msgid,
                    time_ms,
                    tags,
                    text,
                })
            }
            "SJOIN" => {
                let flags = p.get(2).copied().unwrap_or("-");
                Some(LinkMessage::Sjoin {
                    channel: s(0)?,
                    uid: s(1)?,
                    op: flags.contains('o'),
                    voice: flags.contains('v'),
                    // Absent on the pre-TS wire form: "unknown", never resolves.
                    ts: p.get(3).and_then(|v| v.parse().ok()).unwrap_or(0),
                })
            }
            "STOPIC" => Some(LinkMessage::Stopic {
                ts: (msg.tags.iter())
                    .find(|tag| tag.key == "ts")
                    .and_then(|tag| tag.value.as_deref())
                    .and_then(|ts| ts.parse().ok())
                    .unwrap_or(0),
                channel: s(0)?,
                source: s(1)?,
                set_by: s(2)?,
                set_at: p.get(3)?.parse().ok()?,
                text: s(4)?,
            }),
            "SMODE" => {
                // A mode string always begins with `+`/`-`, so a numeric third
                // param unambiguously marks the TS-carrying form.
                let ts_at_2 = p.get(2).and_then(|v| v.parse::<u64>().ok());
                let (ts, flags_at) = match ts_at_2 {
                    Some(ts) => (ts, 3),
                    None => (0, 2),
                };
                Some(LinkMessage::Smode {
                    channel: s(0)?,
                    source: s(1)?,
                    ts,
                    flags: s(flags_at)?,
                    args: p
                        .get(flags_at + 1..)
                        .unwrap_or_default()
                        .iter()
                        .map(|a| (*a).to_owned())
                        .collect(),
                })
            }
            "SKICK" => Some(LinkMessage::Skick {
                channel: s(0)?,
                source: s(1)?,
                target: s(2)?,
                reason: s(3)?,
            }),
            "SAWAY" => Some(LinkMessage::Saway {
                uid: s(0)?,
                reason: s(1),
            }),
            "SSETNAME" => Some(LinkMessage::Ssetname {
                uid: s(0)?,
                realname: s(1)?,
            }),
            "SCHGHOST" => Some(LinkMessage::Schghost {
                uid: s(0)?,
                host: s(1)?,
                user: s(2),
            }),
            "SVC" => Some(LinkMessage::Service {
                sid: s(0)?,
                name: s(1)?,
                kind: s(2)?,
                info: s(3)?,
            }),
            "SVCQUIT" => Some(LinkMessage::ServiceQuit { name: s(0)? }),
            "SACCT" => Some(LinkMessage::AccountSync {
                account: s(0)?,
                updated_ms: s(1)?.parse().ok()?,
                fields: s(2)?,
            }),
            "SKEY" => Some(LinkMessage::KeySync {
                account: s(0)?,
                device: s(1)?,
                updated_ms: s(2)?.parse().ok()?,
                record: s(3)?,
            }),
            "SKMAIL" => Some(LinkMessage::KeyMail {
                id: s(0)?,
                time_ms: s(1)?.parse().ok()?,
                sender: s(2)?,
                recipients: s(3)?,
            }),
            "SKDATA" => Some(LinkMessage::KeyMailData {
                id: s(0)?,
                last: s(1)? == ".",
                piece: s(2)?,
            }),
            "SKACK" => Some(LinkMessage::KeyMailAck {
                device: s(0)?,
                ids: s(1)?,
            }),
            "SKEPT" => {
                let flags = s(5)?;
                Some(LinkMessage::KeptMessage {
                    msgid: s(0)?,
                    time_ms: s(1)?.parse().ok()?,
                    source: s(2)?,
                    account: s(3)?,
                    target: s(4)?,
                    notice: flags.contains('n'),
                    bot: flags.contains('b'),
                    sealed: s(6)?,
                })
            }
            "SACCTDEL" => Some(LinkMessage::AccountDrop {
                account: s(0)?,
                updated_ms: s(1)?.parse().ok()?,
                of: match s(2) {
                    // (What cannot be read must not become "any account".)
                    Some(created_ms) => Some((
                        created_ms.parse().ok()?,
                        s(3).map(|id| id.parse()).transpose().ok()?,
                    )),
                    None => None,
                },
            }),
            "SCALL" => Some(LinkMessage::CallSync {
                id: s(0)?,
                channel: s(1)?,
                state: s(2)?,
            }),
            "SCALLEND" => Some(LinkMessage::CallEnd {
                id: s(0)?,
                reason: s(1).unwrap_or_default(),
            }),
            "SCALLP" => Some(LinkMessage::CallParticipant {
                id: s(0)?,
                uid: s(1)?,
                joined: match s(2)?.as_str() {
                    "+" => true,
                    "-" => false,
                    _ => return None,
                },
                data: s(3).unwrap_or_default(),
            }),
            "SCALLMOD" => Some(LinkMessage::CallModerate {
                id: s(0)?,
                source: s(1)?,
                action: s(2)?,
                target: s(3)?,
                key: s(4)?,
                at: s(5)?
                    .parse()
                    .ok()
                    .filter(|at| *at <= crate::calls::MAX_DECISION_AT)?,
                reason: s(6).unwrap_or_default(),
            }),
            "SCALLINV" => Some(LinkMessage::CallInvite {
                source: s(0)?,
                target: s(1)?,
                id: s(2)?,
            }),
            "SNICKHOLD" => Some(LinkMessage::NickHold {
                nick: s(0)?,
                secs: s(1)?.parse().ok()?,
                account: s(2)?,
            }),
            "SWALLOPS" => Some(LinkMessage::Swallops {
                source: s(0)?,
                text: s(1)?,
            }),
            "SINVITE" => Some(LinkMessage::Sinvite {
                source: s(0)?,
                target: s(1)?,
                channel: s(2)?,
            }),
            "SBAN" => Some(LinkMessage::Sban {
                add: p.first().copied()? == "+",
                mask: s(1)?,
                set_by: s(2)?,
                reason: s(3)?,
            }),
            "SBANEND" => Some(LinkMessage::SbanEnd {
                mask: s(0)?,
                set_by: s(1)?,
                expires_at: p.get(2)?.parse().ok()?,
            }),
            "SACCOUNT" => Some(LinkMessage::Saccount {
                uid: s(0)?,
                account: s(1)?,
            }),
            "SSU" => Some(LinkMessage::Ssu {
                sid: s(0)?,
                uid: s(1)?,
                account: s(2)?,
            }),
            "SPART" => Some(LinkMessage::Spart {
                channel: s(0)?,
                uid: s(1)?,
                reason: s(2)?,
            }),
            "SCMSG" => {
                let (msgid, time_ms, tags, text) = Self::parse_message_tail(p)?;
                Some(LinkMessage::ChanMessage {
                    source: s(0)?,
                    channel: s(1)?,
                    notice: p.get(2).is_some_and(|f| f.eq_ignore_ascii_case("N")),
                    msgid,
                    time_ms,
                    tags,
                    text,
                })
            }
            "SUMODE" => Some(LinkMessage::Sumode {
                uid: s(0)?,
                flags: s(1)?,
            }),
            "SKNOCK" => Some(LinkMessage::Sknock {
                source: s(0)?,
                channel: s(1)?,
                mask: s(2)?,
            }),
            "STAGMSG" => Some(LinkMessage::TagMessage {
                source: s(0)?,
                target: s(1)?,
                tags: tag_section(p.get(2)?).to_owned(),
                origin: p.get(3).and_then(|o| {
                    let (msgid, time) = o.split_once(' ')?;
                    let valid = !msgid.is_empty()
                        && msgid.len() <= 64
                        && msgid.bytes().all(|b| b.is_ascii_graphic() && b != b';');
                    if !valid {
                        return None;
                    }
                    Some((msgid.to_owned(), time.parse().ok()?))
                }),
            }),
            "SMULTI" => {
                let reference = p.first()?;
                if let Some(msgid) = reference.strip_prefix('+') {
                    Some(LinkMessage::MultilineStart {
                        msgid: msgid.to_owned(),
                        source: s(1)?,
                        target: s(2)?,
                        notice: p.get(3).is_some_and(|f| f.eq_ignore_ascii_case("N")),
                        time_ms: p.get(4)?.parse().ok()?,
                        tags: p
                            .get(5)
                            .filter(|t| **t != "*")
                            .and_then(|t| message_tags(t)),
                    })
                } else {
                    Some(LinkMessage::MultilineEnd {
                        msgid: reference.strip_prefix('-')?.to_owned(),
                        source: s(1)?,
                        target: s(2)?,
                    })
                }
            }
            "SREDACT" => Some(LinkMessage::Sredact {
                source: s(0)?,
                target: s(1)?,
                msgid: s(2)?,
                reason: s(3).unwrap_or_default(),
                sealed_for: (msg.tags.iter())
                    .find(|tag| tag.key == "sealed")
                    .and_then(|tag| tag.value.as_deref())
                    .filter(|account| !account.is_empty())
                    .map(str::to_owned),
            }),
            "SRENAME" => Some(LinkMessage::Srename {
                source: s(0)?,
                old: s(1)?,
                new: s(2)?,
                reason: s(3).unwrap_or_default(),
            }),
            "KILL" => Some(LinkMessage::Kill {
                uid: s(0)?,
                reason: s(1)?,
            }),
            "SQUIT" => Some(LinkMessage::Squit {
                sid: s(0)?,
                reason: s(1)?,
            }),
            "ERROR" => Some(LinkMessage::Error { reason: s(0)? }),
            _ => None,
        }
    }
}

/// A section of tags of a peer. It ends at a space, like the one in front of a
/// message: what comes after it would be read as something else later.
fn tag_section(tags: &str) -> &str {
    tags.split(' ').next().unwrap_or_default()
}

/// The tags of a relayed message. A link preview is not among them: a user
/// cannot make one, whatever their server lets through. Nor is a tag with a
/// leading colon, which is lost on the way and would leave another tag.
fn message_tags(tags: &str) -> Option<String> {
    let tags = crate::preview::without_preview(tag_section(tags));
    let kept: Vec<&str> = tags.split(';').filter(|t| !t.starts_with(':')).collect();
    Some(kept.join(";")).filter(|tags| !tags.is_empty() && tags != "*")
}

/// The result of a successful handshake: the peer's identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkPeer {
    /// The peer server's name.
    pub name: String,
    /// The peer server's id (SID).
    pub sid: String,
    /// The peer's description.
    pub description: String,
}

/// A handshake failure.
#[derive(Debug, PartialEq, Eq)]
pub enum HandshakeError {
    /// The `PASS` token did not match.
    BadPassword,
    /// The peer's announced name did not match the expected link.
    UnexpectedServer,
    /// A message was missing or malformed.
    Protocol,
}

/// The msgid a line of the multiline message `batch` carries on the link:
/// the batch msgid itself for the first line, `<batch>/<index>` for the
/// others, with a trailing `c` when the line continues the one before it
/// (`draft/multiline-concat`). A server older than 1.9.1 stores each line on
/// its own: the batch's own `SREDACT` then reaches its first line, and the
/// others follow from the stored message (see
/// [`crate::history::message_pieces`]).
#[must_use]
pub fn batch_line_msgid(batch: &str, index: usize, concat: bool) -> String {
    if index == 0 && !concat {
        return batch.to_owned();
    }
    format!("{batch}/{index}{}", if concat { "c" } else { "" })
}

/// The multiline message a relayed line belongs to and whether it continues
/// the line before it, from its [`batch_line_msgid`].
#[must_use]
pub fn parse_batch_line_msgid(msgid: &str) -> Option<(&str, bool)> {
    let (batch, index) = msgid.rsplit_once('/')?;
    let (digits, concat) = match index.strip_suffix('c') {
        Some(digits) => (digits, true),
        None => (index, false),
    };
    (!batch.is_empty() && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
        .then_some((batch, concat))
}

/// Run the S2S authentication handshake over an already-connected stream.
///
/// Both ends send `PASS` + `SERVER`, then validate the peer's. `read_message`
/// yields the next decoded [`LinkMessage`] (or `None` on EOF); `send` writes one.
///
/// # Errors
///
/// Returns [`HandshakeError`] on a bad token, an unexpected peer name, or a
/// protocol violation.
pub async fn handshake<S, R>(
    local_name: &str,
    local_sid: &str,
    local_desc: &str,
    token: &str,
    expected_peer: &str,
    mut send: S,
    mut read_message: R,
) -> Result<LinkPeer, HandshakeError>
where
    S: FnMut(LinkMessage),
    R: AsyncNext,
{
    send(LinkMessage::Pass {
        token: token.to_owned(),
    });
    send(LinkMessage::Server {
        name: local_name.to_owned(),
        sid: local_sid.to_owned(),
        description: local_desc.to_owned(),
    });

    let pass = read_message.next().await.ok_or(HandshakeError::Protocol)?;
    let LinkMessage::Pass { token: peer_token } = pass else {
        return Err(HandshakeError::Protocol);
    };
    if !tokens_match(&peer_token, token) {
        return Err(HandshakeError::BadPassword);
    }

    let server = read_message.next().await.ok_or(HandshakeError::Protocol)?;
    let LinkMessage::Server {
        name,
        sid,
        description,
    } = server
    else {
        return Err(HandshakeError::Protocol);
    };
    if name != expected_peer {
        return Err(HandshakeError::UnexpectedServer);
    }
    Ok(LinkPeer {
        name,
        sid,
        description,
    })
}

/// Abstracts an async source of [`LinkMessage`]s so [`handshake`] can be tested
/// without a real socket.
pub trait AsyncNext {
    /// The next message, or `None` at end of stream.
    fn next(&mut self) -> impl std::future::Future<Output = Option<LinkMessage>>;
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {

    /// A preview must not come out of tags that did not look like one.
    #[test]
    fn a_preview_cannot_hide_in_the_tags_of_a_message() {
        let read = |line: &str| {
            LinkMessage::from_message(&Message::parse(line.as_bytes()).unwrap()).unwrap()
        };
        let title = "obsidianirc/link-preview-title";
        for tags in [
            format!("{title}=x"),
            format!("{title} ;+a"),
            format!("+a;{title} =x"),
            format!(":{title}=x"),
            format!("{title};:{title}=x"),
            format!("+a;::{title}=x"),
            format!("+a {title}=x"),
        ] {
            let mut lines = vec![format!("SMULTI +m1 1 #c P 7 :{tags}")];
            // (No space can be in the tags of this one.)
            if !tags.contains(' ') {
                lines.push(format!("SMSG 1 2 P m1 7 +z;{tags} :hi"));
            }
            for line in lines {
                let written = read(&line).to_line();
                let written = std::str::from_utf8(&written).unwrap();
                assert!(!written.contains(title), "{line}: {written}");
                assert_eq!(read(written.trim_end()).to_line(), written.as_bytes());
            }
        }
        let tagmsg = read(&format!("STAGMSG 1 #c :+a;{title} ;+b"));
        let LinkMessage::TagMessage { tags, .. } = tagmsg else {
            unreachable!()
        };
        assert_eq!(tags, format!("+a;{title}"));
    }

    #[test]
    fn frames_about_local_channels_never_serialise() {
        let local = LinkMessage::Sjoin {
            channel: "&ops".to_owned(),
            uid: "42TAAAAAB".to_owned(),
            op: true,
            voice: false,
            ts: 1,
        };
        assert!(local.names_local_channel());
        assert!(local.to_line().is_empty());
        let statusmsg = LinkMessage::ChanMessage {
            source: "a!b@c".to_owned(),
            channel: "@&ops".to_owned(),
            notice: false,
            msgid: None,
            time_ms: None,
            tags: None,
            text: "hi".to_owned(),
        };
        assert!(statusmsg.to_line().is_empty());
        let rename = LinkMessage::Srename {
            source: "42TAAAAAB".to_owned(),
            old: "#pub".to_owned(),
            new: "&priv".to_owned(),
            reason: String::new(),
        };
        assert!(rename.to_line().is_empty());
        // Not a name yet, but it would be written as one.
        let msg = Message::parse(b"SRENAME 42TAAAAAB #pub ::&priv").unwrap();
        let rename = LinkMessage::from_message(&msg).unwrap();
        assert!(rename.names_local_channel());
        assert!(rename.to_line().is_empty());
        let network = LinkMessage::Spart {
            channel: "#pub".to_owned(),
            uid: "42TAAAAAB".to_owned(),
            reason: "bye".to_owned(),
        };
        assert!(!network.names_local_channel());
        assert!(!network.to_line().is_empty());
    }

    use super::*;

    #[test]
    fn ban_decision_times_leave_room_for_later_decisions() {
        let parse = |at: &str| {
            let text = format!("SCALLMOD g1aa 1AAAAAAAA BAN * a:erin {at} :r");
            LinkMessage::from_message(&Message::parse(text.as_bytes()).unwrap())
        };
        assert!(parse(&crate::calls::MAX_DECISION_AT.to_string()).is_some());
        assert!(parse(&u64::MAX.to_string()).is_none());
    }

    fn roundtrip(msg: LinkMessage) {
        let line = msg.to_line();
        let text = &line[..line.len() - 2]; // strip CRLF
        let parsed = Message::parse(text).unwrap();
        assert_eq!(LinkMessage::from_message(&parsed), Some(msg));
    }

    #[test]
    fn multiline_frames_round_trip() {
        roundtrip(LinkMessage::MultilineStart {
            msgid: "42T-00000000000000a1".to_owned(),
            source: "alice!a@h".to_owned(),
            target: "#rust".to_owned(),
            notice: false,
            time_ms: 1_700_000_000_000,
            tags: Some("+draft/reply=x".to_owned()),
        });
        roundtrip(LinkMessage::MultilineStart {
            msgid: "m1".to_owned(),
            source: "alice!a@h".to_owned(),
            target: "bob".to_owned(),
            notice: true,
            time_ms: 5,
            tags: None,
        });
        roundtrip(LinkMessage::MultilineEnd {
            msgid: "m1".to_owned(),
            source: "alice!a@h".to_owned(),
            target: "bob".to_owned(),
        });
    }

    #[test]
    fn batch_line_msgids_round_trip() {
        assert_eq!(batch_line_msgid("42T-a", 3, false), "42T-a/3");
        assert_eq!(batch_line_msgid("42T-a", 0, false), "42T-a");
        assert_eq!(parse_batch_line_msgid("42T-a/3"), Some(("42T-a", false)));
        assert_eq!(
            parse_batch_line_msgid(&batch_line_msgid("42T-a", 0, true)),
            Some(("42T-a", true))
        );
        assert_eq!(parse_batch_line_msgid("42T-0000000000000005"), None);
        assert_eq!(parse_batch_line_msgid("/3"), None);
        assert_eq!(parse_batch_line_msgid("a/x"), None);
    }

    #[test]
    fn messages_round_trip() {
        roundtrip(LinkMessage::CallSync {
            id: "g1aa0f".into(),
            channel: "#room".into(),
            state: r##"{"display":"#Room","mode":"sfu"}"##.into(),
        });
        for reason in ["ended", ""] {
            roundtrip(LinkMessage::CallEnd {
                id: "g1aa0f".into(),
                reason: reason.into(),
            });
        }
        roundtrip(LinkMessage::CallParticipant {
            id: "g1aa0f".into(),
            uid: "42BAAAAAA".into(),
            joined: true,
            data: r#"{"nick":"bob","party":"a:bob"}"#.into(),
        });
        for reason in ["left", ""] {
            roundtrip(LinkMessage::CallParticipant {
                id: "g1aa0f".into(),
                uid: "42BAAAAAA".into(),
                joined: false,
                data: reason.into(),
            });
        }
        for (source, action, target, reason) in [
            ("42BAAAAAA", "BAN", "*", "spam"),
            ("42BAAAAAA", "KICK", "1AAAAAAAB", ""),
            ("42B", "UNBAN", "*", ""),
            ("42B", "FLOOR", "*", ""),
        ] {
            roundtrip(LinkMessage::CallModerate {
                id: "g1aa0f".into(),
                source: source.into(),
                action: action.into(),
                target: target.into(),
                key: "a:erin".into(),
                at: 1_700_000_000_000,
                reason: reason.into(),
            });
        }
        roundtrip(LinkMessage::CallInvite {
            source: "42BAAAAAA".into(),
            target: "1AAAAAAAB".into(),
            id: "g1aa0f".into(),
        });
        roundtrip(LinkMessage::Pass {
            token: "s3cret".into(),
        });
        roundtrip(LinkMessage::Server {
            name: "irc.b.net".into(),
            sid: "42B".into(),
            description: "Hub B".into(),
        });
        roundtrip(LinkMessage::Uid {
            sid: "42B".into(),
            uid: "42BAAAAAA".into(),
            lamport: 17,
            nick: "bob".into(),
            user: "~bob".into(),
            host: "cloak.b".into(),
            account: "bob".into(),
            realname: "Bob Q".into(),
        });
        roundtrip(LinkMessage::Squit {
            sid: "42B".into(),
            reason: "ping timeout".into(),
        });
        roundtrip(LinkMessage::Sserver {
            name: "irc.c.net".into(),
            sid: "3CC".into(),
            uplink: "42B".into(),
            description: "Leaf C".into(),
        });
        roundtrip(LinkMessage::Nick {
            uid: "42BAAAAAA".into(),
            nick: "bob_".into(),
        });
        roundtrip(LinkMessage::Quit {
            uid: "42BAAAAAA".into(),
            reason: "Client Quit".into(),
        });
        roundtrip(LinkMessage::UserMessage {
            source: "alice!~a@host".into(),
            target: "bob".into(),
            notice: false,
            msgid: Some("42F-0000000000000001".into()),
            time_ms: Some(1_720_000_000_123),
            tags: Some("+typing=active".into()),
            text: "hello across the link".into(),
        });
        roundtrip(LinkMessage::UserMessage {
            source: "srv".into(),
            target: "bob".into(),
            notice: true,
            msgid: None,
            time_ms: None,
            tags: None,
            text: "notice text".into(),
        });
        roundtrip(LinkMessage::Sjoin {
            channel: "#global".into(),
            uid: "42BAAAAAA".into(),
            op: false,
            voice: false,
            ts: 1_720_000_000,
        });
        roundtrip(LinkMessage::Sjoin {
            channel: "#global".into(),
            uid: "42BAAAAAA".into(),
            op: true,
            voice: true,
            ts: 1_720_000_000,
        });
        roundtrip(LinkMessage::Stopic {
            ts: 0,
            channel: "#global".into(),
            source: "42BAAAAAA".into(),
            set_by: "bob".into(),
            set_at: 1234,
            text: "new topic".into(),
        });
        roundtrip(LinkMessage::Stopic {
            ts: 1_720_000_000,
            channel: "#global".into(),
            source: "*".into(),
            set_by: "bob".into(),
            set_at: 1234,
            text: String::new(), // cleared topic round-trips
        });
        roundtrip(LinkMessage::Smode {
            channel: "#global".into(),
            source: "42BAAAAAA".into(),
            ts: 1_720_000_000,
            flags: "+mk-l".into(),
            args: vec!["sekret".into()],
        });
        roundtrip(LinkMessage::Smode {
            channel: "#global".into(),
            source: "*".into(),
            ts: 1_720_000_000,
            flags: "+o".into(),
            args: vec!["42BAAAAAA".into()],
        });
        roundtrip(LinkMessage::Skick {
            channel: "#global".into(),
            source: "42BAAAAAA".into(),
            target: "1AA7".into(),
            reason: "flooding".into(),
        });
        roundtrip(LinkMessage::Saway {
            uid: "42BAAAAAA".into(),
            reason: Some("gone fishing".into()),
        });
        roundtrip(LinkMessage::Saway {
            uid: "42BAAAAAA".into(),
            reason: None,
        });
        roundtrip(LinkMessage::Saccount {
            uid: "42BAAAAAA".into(),
            account: "bob".into(),
        });
        roundtrip(LinkMessage::Saccount {
            uid: "42BAAAAAA".into(),
            account: "*".into(),
        });
        roundtrip(LinkMessage::Spart {
            channel: "#global".into(),
            uid: "42BAAAAAA".into(),
            reason: "Leaving".into(),
        });
        roundtrip(LinkMessage::ChanMessage {
            source: "alice!~a@host".into(),
            channel: "#global".into(),
            notice: false,
            msgid: Some("42F-00000000000000ff".into()),
            time_ms: Some(1_720_000_000_456),
            tags: None,
            text: "hi channel".into(),
        });
        roundtrip(LinkMessage::TagMessage {
            source: "alice!~a@host".into(),
            target: "#global".into(),
            tags: "+typing=active".into(),
            origin: None,
        });
        roundtrip(LinkMessage::TagMessage {
            source: "alice!~a@host".into(),
            target: "#global".into(),
            tags: "+draft/react=x;+draft/reply=m1".into(),
            origin: Some(("42F-00000000000000ff".into(), 1_720_000_000_456)),
        });
        for sealed_for in [None, Some("bob".to_owned()), Some("a;b\\c".to_owned())] {
            roundtrip(LinkMessage::Sredact {
                source: "42BAAAAAA".into(),
                target: "#global".into(),
                msgid: "42F-00000000000000ff".into(),
                reason: "oops".into(),
                sealed_for,
            });
        }
        roundtrip(LinkMessage::Srename {
            source: "42BAAAAAA".into(),
            old: "#global".into(),
            new: "#worldwide".into(),
            reason: "rebrand".into(),
        });
        roundtrip(LinkMessage::Ssetname {
            uid: "42BAAAAAA".into(),
            realname: "Bob Q. Public".into(),
        });
        roundtrip(LinkMessage::Schghost {
            uid: "42BAAAAAA".into(),
            host: "staff.b.net".into(),
            user: None,
        });
        roundtrip(LinkMessage::Schghost {
            uid: "42BAAAAAA".into(),
            host: "staff.b.net".into(),
            user: Some("~new".into()),
        });
        roundtrip(LinkMessage::Service {
            sid: "1AB".to_owned(),
            name: "stats".to_owned(),
            kind: "0".to_owned(),
            info: "Network statistics".to_owned(),
        });
        roundtrip(LinkMessage::ServiceQuit {
            name: "stats".to_owned(),
        });
        roundtrip(LinkMessage::AccountSync {
            account: "Alice".to_owned(),
            updated_ms: 7,
            fields: "ph=$argon2id$v=19$m=19456,t=2,p=1$x$y;v=1".to_owned(),
        });
        for of in [None, Some((5, None)), Some((5, Some(u64::MAX >> 1)))] {
            roundtrip(LinkMessage::AccountDrop {
                account: "Alice".to_owned(),
                updated_ms: 7,
                of,
            });
        }
        // One that names no account that can be read is for none.
        for line in ["SACCTDEL a 7 x", "SACCTDEL a 7 5 x", "SACCTDEL a 7 -5"] {
            let msg = Message::parse(line.as_bytes()).unwrap();
            assert_eq!(LinkMessage::from_message(&msg), None, "{line}");
        }
        roundtrip(LinkMessage::KeySync {
            account: "alice".to_owned(),
            device: "phone".to_owned(),
            updated_ms: 3,
            record: "{\"identity_key\":\"x\"}".to_owned(),
        });
        for (notice, bot) in [(false, false), (true, false), (false, true), (true, true)] {
            roundtrip(LinkMessage::KeptMessage {
                msgid: "10A-1".to_owned(),
                time_ms: 4,
                source: "alice!~a@example.org".to_owned(),
                account: "alice".to_owned(),
                target: "bob".to_owned(),
                notice,
                bot,
                sealed: "1:AAEAAh".to_owned(),
            });
        }
        roundtrip(LinkMessage::NickHold {
            nick: "alice".to_owned(),
            secs: 60,
            account: "*".to_owned(),
        });
        roundtrip(LinkMessage::Swallops {
            source: "alice!~a@host".into(),
            text: "network maintenance in 5 minutes".into(),
        });
        roundtrip(LinkMessage::Sinvite {
            source: "42BAAAAAA".into(),
            target: "42F7".into(),
            channel: "#secret".into(),
        });
        roundtrip(LinkMessage::Sban {
            add: true,
            mask: "*!*@bad.example".into(),
            set_by: "alice".into(),
            reason: "spam".into(),
        });
        roundtrip(LinkMessage::Sban {
            add: false,
            mask: "*!*@bad.example".into(),
            set_by: "alice".into(),
            reason: "".into(),
        });
        roundtrip(LinkMessage::SbanEnd {
            mask: "*!*@bad.example".into(),
            set_by: "alice".into(),
            expires_at: 1_900_000_000,
        });
    }

    #[test]
    fn lamport_orders_events() {
        let clock = Lamport::default();
        assert_eq!(clock.tick(), 1);
        assert_eq!(clock.tick(), 2);
        assert_eq!(clock.observe(10), 11); // jump past a peer's time
        assert_eq!(clock.tick(), 12);
    }

    struct VecSource(std::collections::VecDeque<LinkMessage>);
    impl AsyncNext for VecSource {
        async fn next(&mut self) -> Option<LinkMessage> {
            self.0.pop_front()
        }
    }

    #[tokio::test]
    async fn handshake_accepts_matching_peer() {
        let mut sent = Vec::new();
        let peer = VecSource(
            [
                LinkMessage::Pass {
                    token: "tok".into(),
                },
                LinkMessage::Server {
                    name: "irc.b.net".into(),
                    sid: "42B".into(),
                    description: "B".into(),
                },
            ]
            .into(),
        );
        let result = handshake(
            "irc.a.net",
            "42A",
            "A",
            "tok",
            "irc.b.net",
            |m| sent.push(m),
            peer,
        )
        .await;
        assert_eq!(result.unwrap().sid, "42B");
        assert_eq!(sent.len(), 2); // we sent PASS + SERVER
    }

    #[tokio::test]
    async fn handshake_rejects_bad_token() {
        let peer = VecSource(
            [LinkMessage::Pass {
                token: "wrong".into(),
            }]
            .into(),
        );
        let result = handshake("a", "1", "A", "tok", "b", |_| {}, peer).await;
        assert_eq!(result, Err(HandshakeError::BadPassword));
    }

    /// How old a topic's channel is, and whether a server goes by that, is in
    /// message tags, which older servers ignore.
    #[test]
    fn a_topic_s_channel_has_an_age_that_may_be_missing() {
        let parsed = |line: &str| {
            LinkMessage::from_message(&Message::parse(line.as_bytes()).unwrap()).unwrap()
        };
        for (tag, age) in [
            ("@ts=1748000001 ", 1_748_000_001),
            ("@a=b;ts=5;c ", 5),
            ("", 0),
            ("@ts ", 0),
            ("@ts=-5 ", 0),
            ("@ts=soon ", 0),
            ("@ts=99999999999999999999 ", 0),
        ] {
            let expected = LinkMessage::Stopic {
                ts: age,
                channel: "#c".to_owned(),
                source: "1AA1".to_owned(),
                set_by: "bob".to_owned(),
                set_at: 7,
                text: "a topic".to_owned(),
            };
            let line = format!("{tag}STOPIC #c 1AA1 bob 7 :a topic");
            assert_eq!(parsed(&line), expected, "{line}");
        }
        for (line, knows) in [("@topic-ts PING :1AA", true), ("PING :1AA", false)] {
            let expected = LinkMessage::Ping {
                token: "1AA".to_owned(),
                topic_ts: knows,
            };
            assert_eq!(parsed(line), expected);
            assert_eq!(&expected.to_line()[..], format!("{line}\r\n").as_bytes());
        }
    }
}
