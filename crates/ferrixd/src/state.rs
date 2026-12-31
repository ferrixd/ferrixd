//! Shared server state: the client and channel registries.
//!
//! Concurrency model: one Tokio task per connection, each owning a
//! bounded outbound mailbox ([`Outbound`], the SendQ). Global state lives in sharded
//! [`DashMap`] registries so a lookup or a channel broadcast touches only the
//! relevant shard, not a global lock.
//!
//! Locking discipline — to stay deadlock-free:
//!  * at most one channel lock is held at a time;
//!  * a channel lock may be held while touching a member's *mailbox* (a
//!    non-blocking send), but never while locking another member's [`ClientData`];
//!  * to read member identities, take a [`ChannelEntry::member_snapshot`] first,
//!    then read each client's data with no channel lock held.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use parking_lot::{Mutex, RwLock};
use tokio::sync::{Notify, mpsc};

use crate::account::AccountStore;
use crate::cap::CapSet;
use crate::casemap::CaseMapping;
use crate::chanreg::{self, ChanRegStore, RegisteredChannel};
use crate::config::Config;
use crate::history::History;
use crate::metrics::Metrics;
use crate::s2s::LinkMessage;
use crate::timedban;
use crate::wire::Line;

/// Seconds since the Unix epoch, or 0 if the clock is before it.
#[must_use]
pub fn now_unix() -> u64 {
    #[cfg(test)]
    if let Some(now) = TEST_CLOCK.get() {
        return now;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
thread_local! {
    /// What [`now_unix`] says on this thread, if a test sets the time.
    pub(crate) static TEST_CLOCK: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

/// Drain phases (`Server::drain_status`).
const DRAIN_SERVING: u8 = 0;
/// Waiting for clients to leave (or the grace period to end).
const DRAIN_CLIENTS: u8 = 1;
/// Waiting for the persistence queue to commit.
const DRAIN_PERSISTENCE: u8 = 2;
/// Every step done; the process shuts down after [`DRAIN_LINGER`].
const DRAIN_COMPLETE: u8 = 3;
/// How long a completed drain keeps the process (and its control socket)
/// alive, so a waiting `ferrixd ctl drain --wait` receives the verdict.
const DRAIN_LINGER: std::time::Duration = std::time::Duration::from_secs(1);

/// Milliseconds since the Unix epoch, or 0 if the clock is before it.
#[must_use]
pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Convert days-since-Unix-epoch to a `(year, month, day)` civil date
/// (Howard Hinnant's days-from-civil algorithm, inverted).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

/// Days since the Unix epoch for a civil `(year, month, day)` (Howard Hinnant's
/// days-from-civil algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Parse an IRCv3 `server-time` timestamp (`YYYY-MM-DDTHH:MM:SS[.sss]Z`) into
/// epoch milliseconds. Returns `None` if malformed.
#[must_use]
pub fn parse_server_time(s: &str) -> Option<u64> {
    let b = s.as_bytes();
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year: i64 = s.get(0..4)?.parse().ok()?;
    let month: i64 = s.get(5..7)?.parse().ok()?;
    let day: i64 = s.get(8..10)?.parse().ok()?;
    let hour: i64 = s.get(11..13)?.parse().ok()?;
    let min: i64 = s.get(14..16)?.parse().ok()?;
    let sec: i64 = s.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let ms: i64 = if b.get(19) == Some(&b'.') {
        s.get(20..23).and_then(|m| m.parse().ok()).unwrap_or(0)
    } else {
        0
    };
    let total = days_from_civil(year, month, day) * 86_400 + hour * 3600 + min * 60 + sec;
    if total < 0 {
        return None;
    }
    Some((total as u64) * 1000 + ms as u64)
}

/// Format epoch milliseconds as an IRCv3 `server-time` timestamp
/// (`YYYY-MM-DDTHH:MM:SS.sssZ`).
#[must_use]
pub fn format_server_time(millis: u64) -> String {
    let secs = millis / 1000;
    let ms = millis % 1000;
    let rem = secs % 86_400;
    let (hour, min, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z")
}

/// Format Unix seconds as a `YYYY-MM-DD HH:MM:SS UTC` string, without pulling in
/// a date crate.
#[must_use]
pub fn format_datetime(secs: u64) -> String {
    let rem = secs % 86_400;
    let (hour, min, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (year, month, day) = civil_from_days((secs / 86_400) as i64);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{min:02}:{sec:02} UTC")
}

/// A message queued for delivery to a client's socket.
#[derive(Debug, Clone)]
pub enum Outbound {
    /// Write these bytes.
    Line(Bytes),
    /// Write these bytes, then close the connection.
    Close(Bytes),
}

/// Sender end of a client's bounded outbound mailbox (the SendQ).
pub type Mailbox = mpsc::Sender<Outbound>;
/// Receiver end, drained by the connection's writer task.
pub type MailboxRx = mpsc::Receiver<Outbound>;

/// What [`Server::notice_entry`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeOutcome {
    /// At least one connection of the user queued the whole notice.
    Queued,
    /// The user is connected, but no connection could take it.
    NotQueued,
    /// No registered, connected local user (or a service).
    NoUser,
}

/// What [`Server::drop_account_outcome`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountDrop {
    /// The account was deleted.
    Dropped,
    /// No such self-managed account (or a newer registration of it).
    Refused,
    /// The account was there, but deleting its row failed: it stays.
    StoreFailed,
    /// A network drop: the account is gone here, but deleting its row
    /// failed; the deletion is retried (see
    /// [`Server::retry_account_deletes`]).
    Pending,
}

/// Immutable-after-startup server identity and policy.
#[derive(Debug, Clone)]
pub struct ServerInfo {
    /// This server's name (used as the source of server-generated messages).
    pub name: String,
    /// This server's id (SID) for S2S linking.
    pub sid: String,
    /// Advertised network name (`ISUPPORT NETWORK`).
    pub network: String,
    /// Server description (`LINKS`, `WHOIS`, S2S `SERVER` line).
    pub description: String,
    /// Optional network icon URL (`draft/network-icon`), advertised as the
    /// `draft/ICON` ISUPPORT token when set.
    pub icon: Option<String>,
    /// Version string.
    pub version: String,
    /// Human-readable creation time, captured at startup.
    pub created: String,
    /// Case-folding rule for the whole network.
    pub casemapping: CaseMapping,
    /// Accepted channel prefixes (`CHANTYPES`), a subset of
    /// [`crate::casemap::SUPPORTED_CHANTYPES`].
    pub chantypes: String,
    /// Message-of-the-day lines (may be empty).
    pub motd: Vec<String>,
    /// Maximum retained messages per target for `chathistory`.
    pub history_len: usize,
    /// Maximum number of distinct in-memory history targets (memory bound).
    pub history_max_targets: usize,
    /// Maximum channels a client may be in at once (`CHANLIMIT`/`MAXCHANNELS`).
    pub max_channels: usize,
    /// HMAC key for host cloaking; `None` disables cloaking.
    pub cloak_key: Option<String>,
    /// IRCv3 `sts` policy advertised in `CAP LS` (see [`crate::config::StsConfig`]).
    pub sts: Option<crate::config::StsConfig>,
}

/// At most this many multiline messages are collected from peers at once
/// (beyond it, a message's lines are delivered one by one).
const MAX_REMOTE_BATCHES: usize = 256;

/// A multiline message a peer relays (`SMULTI`), collected line by line.
#[derive(Debug, Clone)]
pub struct RemoteBatch {
    /// The peer it arrives from.
    origin_sid: String,
    source: String,
    target: String,
    notice: bool,
    time_ms: u64,
    /// The batch's client-only tags.
    tags: Option<String>,
    /// The lines and whether each continues the one before it.
    lines: Vec<(String, bool)>,
    /// The msgid each line arrived under: forwarded unchanged, so a server
    /// older than 1.9.1 further on stores what the origin's `REDACT` names.
    ids: Vec<String>,
    bytes: usize,
    opened: std::time::Instant,
    /// More arrived than a valid sender relays: the message is dropped.
    overflowed: bool,
    /// Redacted while still being collected: the message is dropped.
    redacted: bool,
    /// The (folded) names its destination had before a rename: frames sent
    /// before the peer learned of it still name it so.
    earlier: Vec<String>,
    /// For a private message, the user it was for when it opened: it goes
    /// to that user alone, whatever name it has by its end. One that left
    /// meanwhile gets nothing, nor does whoever took its nick.
    recipient: Option<BatchRecipient>,
    /// Who began it, as they were then, or, once they left, as they were
    /// last: their nick can be another's by its end.
    sender: Option<RemoteUser>,
    /// For a channel message, the channel it was for when it opened: a
    /// channel created under that name meanwhile is another one (its
    /// history starts afresh, see [`Server::begin_join`]) and gets nothing.
    /// It goes to that channel, under the name it has by then.
    channel: Option<Weak<ChannelEntry>>,
    /// The registration of that channel when it opened: a registered
    /// channel keeps its messages across empty periods, under the same
    /// registration (not another one under its name since).
    registration: Option<u64>,
}

/// The user a private multiline message from a peer is for.
#[derive(Debug, Clone, PartialEq, Eq)]
enum BatchRecipient {
    /// A local user, by its client id.
    Local(u64),
    /// A user on another server, by its UID and the epoch it has here (see
    /// [`Server::remote_identity`]): the uid of a server that restarted
    /// names another user.
    Remote(String, String),
}

impl RemoteBatch {
    fn expired(&self) -> bool {
        self.opened.elapsed() > crate::session::CLIENT_BATCH_TIMEOUT
    }

    /// Whether a frame for the (folded) target `folded` is for this batch's
    /// destination, under its name or one it had.
    fn names(&self, server: &Server, folded: &str) -> bool {
        server.fold(&self.target) == folded || self.earlier.iter().any(|name| name == folded)
    }
}

/// The most lines a collected multiline message from a peer may have: a
/// valid sender's lines re-cut to the wire (see
/// [`crate::history::MIN_PIECE`]).
const MAX_REMOTE_BATCH_LINES: usize = crate::cap::MULTILINE_MAX_LINES
    + crate::cap::MULTILINE_MAX_BYTES.div_ceil(crate::history::MIN_PIECE);

/// Whether a receiver takes `pieces` as one collected multiline message:
/// within the limits [`Server::remote_batch_line`] holds a peer to.
pub(crate) fn fits_remote_batch<'a>(pieces: impl IntoIterator<Item = &'a str>) -> bool {
    let mut bytes = 0;
    for (lines, text) in pieces.into_iter().enumerate() {
        if lines >= MAX_REMOTE_BATCH_LINES
            || bytes + text.len() > 2 * crate::cap::MULTILINE_MAX_BYTES
        {
            return false;
        }
        bytes += text.len() + 1;
    }
    true
}

fn message_kind(notice: bool) -> crate::history::MessageKind {
    if notice {
        crate::history::MessageKind::Notice
    } else {
        crate::history::MessageKind::PrivMsg
    }
}

/// A multiline message's text: lines joined by line feeds, a continued
/// line without one.
fn join_batch_lines(lines: &[(String, bool)]) -> String {
    let mut text = String::new();
    for (i, (line, concat)) in lines.iter().enumerate() {
        if i > 0 && !concat {
            text.push('\n');
        }
        text.push_str(line);
    }
    text
}

/// A multiline message relayed from a peer, as it is delivered and passed on.
struct RemoteMultiline<'a> {
    msgid: &'a str,
    source: &'a str,
    /// The target as recipients see it (a channel, with its STATUSMSG
    /// sigil, or the recipient's nick).
    target: &'a str,
    notice: bool,
    time_ms: u64,
    tags: Option<&'a str>,
    account: Option<String>,
    /// The network-wide ID of the source.
    sender: Option<String>,
    bot: bool,
    oper: bool,
}

impl RemoteMultiline<'_> {
    fn command(&self) -> &'static str {
        if self.notice { "NOTICE" } else { "PRIVMSG" }
    }

    /// The message as recipients get it: a `draft/multiline` batch to those
    /// with that cap, each non-blank line as a message of its own to the
    /// others (a blank line only exists inside the batch). Each part says
    /// whether only batch recipients get it.
    fn parts(&self, history: &History, lines: &[(String, bool)]) -> RemoteParts {
        use crate::cap::Cap;
        let time = format_server_time(self.time_ms);
        let reference = history.next_msgid();
        let mut start = crate::deliver::Event::new(format!(
            ":{} BATCH +{reference} draft/multiline {}",
            self.source, self.target
        ))
        .with_msgid(self.msgid.to_owned())
        .with_time(time.clone())
        .with_account(self.account.clone())
        .with_bot(self.bot)
        .with_oper(self.oper);
        if let Some(tags) = self.tags {
            start = start.with_client_tags(tags.to_owned());
        }
        let mut parts = Vec::with_capacity(lines.len() + 2);
        parts.push((start, true));
        let mut first = None;
        for (text, concat) in lines {
            let mut event = crate::deliver::Event::new(format!(
                ":{} {} {} :{text}",
                self.source,
                self.command(),
                self.target
            ))
            .with_time(time.clone())
            .with_account(self.account.clone())
            .with_sender(self.sender.clone())
            .with_bot(self.bot)
            .with_oper(self.oper)
            .with_batch(Cap::Multiline, reference.clone())
            .with_fallback_tags(self.tags.map(str::to_owned));
            if *concat {
                event = event.with_client_tags("draft/multiline-concat".to_owned());
            }
            // Recipients outside the batch see the msgid on the first line
            // they get.
            if first.is_none() && !text.is_empty() {
                event = event.with_msgid(self.msgid.to_owned());
                first = Some(event.clone());
            }
            parts.push((event, text.is_empty()));
        }
        parts.push((
            crate::deliver::Event::new(format!(":{} BATCH -{reference}", self.source)),
            true,
        ));
        RemoteParts {
            parts,
            first,
            rendered: Vec::new(),
        }
    }

    /// The link frames that pass the message on: `SMULTI +`, its lines (as
    /// channel or user messages), `SMULTI -`. When a plugin here grew the
    /// lines past what the next receiver collects ([`fits_remote_batch`]),
    /// they go without `SMULTI`, one by one under their own msgids, as the
    /// origin does in the same case.
    fn frames(&self, lines: &[(String, bool)], ids: &[String], channel: bool) -> Vec<Bytes> {
        use crate::s2s::LinkMessage;
        let framed = fits_remote_batch(lines.iter().map(|(text, _)| text.as_str()));
        let mut frames = Vec::with_capacity(lines.len() + 2);
        if framed {
            frames.push(
                LinkMessage::MultilineStart {
                    msgid: self.msgid.to_owned(),
                    source: self.source.to_owned(),
                    target: self.target.to_owned(),
                    notice: self.notice,
                    time_ms: self.time_ms,
                    tags: self.tags.map(str::to_owned),
                }
                .to_line(),
            );
        }
        for (index, (text, concat)) in lines.iter().enumerate() {
            let msgid = Some(
                ids.get(index)
                    .cloned()
                    .unwrap_or_else(|| crate::s2s::batch_line_msgid(self.msgid, index, *concat)),
            );
            let line = if channel {
                LinkMessage::ChanMessage {
                    source: self.source.to_owned(),
                    channel: self.target.to_owned(),
                    notice: self.notice,
                    msgid,
                    time_ms: Some(self.time_ms),
                    tags: self.tags.map(str::to_owned),
                    text: text.clone(),
                }
            } else {
                LinkMessage::UserMessage {
                    source: self.source.to_owned(),
                    target: self.target.to_owned(),
                    notice: self.notice,
                    msgid,
                    time_ms: Some(self.time_ms),
                    tags: self.tags.map(str::to_owned),
                    text: text.clone(),
                }
            };
            frames.push(line.to_line());
        }
        if framed {
            frames.push(
                LinkMessage::MultilineEnd {
                    msgid: self.msgid.to_owned(),
                    source: self.source.to_owned(),
                    target: self.target.to_owned(),
                }
                .to_line(),
            );
        }
        frames
    }
}

/// A relayed multiline message rendered for local recipients (see
/// [`RemoteMultiline::parts`]).
struct RemoteParts {
    /// Each line or batch frame, and whether only batch recipients get it.
    parts: Vec<(crate::deliver::Event, bool)>,
    /// The first non-blank line, which carries the msgid (for Web Push).
    first: Option<crate::deliver::Event>,
    /// The whole message as rendered so far, by the recipient's caps.
    rendered: Vec<(u64, Bytes)>,
}

impl RemoteParts {
    /// Every line a connection with `caps` gets, in one piece.
    fn bytes_for(&mut self, caps: crate::cap::CapSet) -> Bytes {
        if let Some((_, bytes)) = self.rendered.iter().find(|(k, _)| *k == caps.bits()) {
            return bytes.clone();
        }
        let batch = caps.admits(crate::cap::Cap::Multiline);
        let mut out = Vec::new();
        for (event, batch_only) in &self.parts {
            if batch || !batch_only {
                out.extend_from_slice(&event.render_for(caps));
            }
        }
        let bytes = Bytes::from(out);
        self.rendered.push((caps.bits(), bytes.clone()));
        bytes
    }

    /// Queue the message on each of `entry`'s connections, rendered for
    /// the caps that connection negotiated, as one queue entry: a message of
    /// more lines than the connection's SendQ holds does not overflow it,
    /// and its lines reach the socket in order, with nothing in between.
    fn send_to(&mut self, entry: &ClientEntry) {
        entry.for_each_connection(|conn| {
            let bytes = self.bytes_for(conn.own_caps());
            if !bytes.is_empty() {
                conn.send_direct(bytes);
            }
        });
    }
}

/// How many locks [`Server::history_order`] spreads conversations over.
const HISTORY_ORDER_STRIPES: usize = 64;

/// The [`Server::history_order`] lock `key` uses.
fn history_order_stripe(key: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    usize::try_from(hasher.finish() % HISTORY_ORDER_STRIPES as u64).unwrap_or(0)
}

/// How many local multiline messages [`RelayedLines`] remembers.
const MAX_RELAYED_BATCHES: usize = 4096;

/// The line msgids of recently relayed local multiline messages, by batch
/// msgid, oldest forgotten first, each with the channel it went to (none
/// for a DM): a REDACT names a batch's lines only in that channel.
#[derive(Debug, Default)]
struct RelayedLines {
    lines: HashMap<String, (Option<std::sync::Weak<ChannelEntry>>, Vec<String>)>,
    order: std::collections::VecDeque<String>,
}

impl RelayedLines {
    fn note(&mut self, batch: &str, line: &str, channel: Option<&Arc<ChannelEntry>>) {
        if let Some((_, lines)) = self.lines.get_mut(batch) {
            lines.push(line.to_owned());
            return;
        }
        while self.order.len() >= MAX_RELAYED_BATCHES {
            if let Some(oldest) = self.order.pop_front() {
                self.lines.remove(&oldest);
            }
        }
        self.order.push_back(batch.to_owned());
        self.lines.insert(
            batch.to_owned(),
            (channel.map(Arc::downgrade), vec![line.to_owned()]),
        );
    }

    fn knows(&self, batch: &str, line: &str) -> bool {
        self.lines
            .get(batch)
            .is_some_and(|(_, lines)| lines.iter().any(|l| l == line))
    }

    fn take(&mut self, batch: &str) -> Vec<String> {
        let Some((_, lines)) = self.lines.remove(batch) else {
            return Vec::new();
        };
        self.order.retain(|b| b != batch);
        lines
    }

    /// The lines of `batch` if it went to `channel` (the same channel
    /// whatever its name now; a new one under a reused name is another).
    fn take_in(&mut self, batch: &str, channel: &Arc<ChannelEntry>) -> Vec<String> {
        let sent_here = self.lines.get(batch).is_some_and(|(sent, _)| {
            sent.as_ref()
                .is_some_and(|sent| std::ptr::eq(sent.as_ptr(), Arc::as_ptr(channel)))
        });
        if sent_here {
            self.take(batch)
        } else {
            Vec::new()
        }
    }
}

/// How many renamed-away channel names [`RenamedChannels`] remembers.
const MAX_RENAMED_CHANNELS: usize = 1024;

/// How many channels [`RenamedChannels`] remembers renamed away from one
/// name (a name reused and renamed away again), oldest forgotten first.
const MAX_RENAMES_PER_NAME: usize = 8;

/// The channels recently renamed away from a name, by that (folded) name,
/// oldest forgotten first: a REDACT from a server that has not seen the
/// rename yet still finds the message under the channel's name now.
///
/// Each channel renamed away from a name has its own route there (a name
/// reused and renamed away again does not overwrite the first), and a
/// route keeps the name its channel had last: a registered channel reaped
/// meanwhile keeps its history under that name.
#[derive(Debug, Default)]
struct RenamedChannels {
    by_old: HashMap<String, Vec<RenameRoute>>,
    order: std::collections::VecDeque<String>,
}

/// A channel renamed away from a name, and the (folded) name it had last.
#[derive(Debug)]
struct RenameRoute {
    channel: std::sync::Weak<ChannelEntry>,
    name: String,
}

impl RenameRoute {
    fn is(&self, channel: &Arc<ChannelEntry>) -> bool {
        // A route's weak reference keeps its channel's allocation, so no
        // other channel can share the address.
        std::ptr::eq(self.channel.as_ptr(), Arc::as_ptr(channel))
    }
}

impl RenamedChannels {
    fn note(&mut self, old: &str, new: &str, channel: &Arc<ChannelEntry>) {
        // The routes to it from names it had before follow it, as do the
        // routes to a channel gone from `old` since (a registered channel
        // reaped and joined again is a new entry): the history under `old`
        // moves with this rename, and a route follows its history. A route
        // to a listed channel names it as it is now, so one that names
        // `old` and is not `channel` is gone from the list, whether or not
        // something still holds its entry.
        for route in self.by_old.values_mut().flatten() {
            if route.is(channel) || route.name == old {
                new.clone_into(&mut route.name);
            }
        }
        let routes = self.by_old.entry(old.to_owned()).or_default();
        let known = !routes.is_empty();
        routes.retain(|route| !route.is(channel));
        routes.push(RenameRoute {
            channel: Arc::downgrade(channel),
            name: new.to_owned(),
        });
        if routes.len() > MAX_RENAMES_PER_NAME {
            routes.remove(0);
        }
        if known {
            self.order.retain(|name| name != old);
        }
        while self.order.len() >= MAX_RENAMED_CHANNELS {
            if let Some(oldest) = self.order.pop_front() {
                self.by_old.remove(&oldest);
            }
        }
        self.order.push_back(old.to_owned());
    }

    /// The channels renamed away from `old`: each live one, or the name it
    /// had last if it is gone.
    fn get(&self, old: &str) -> Vec<(Option<Arc<ChannelEntry>>, String)> {
        self.by_old.get(old).map_or_else(Vec::new, |routes| {
            routes
                .iter()
                .map(|route| (route.channel.upgrade(), route.name.clone()))
                .collect()
        })
    }
}

/// A user on a linked (remote) server, learned over S2S.
#[derive(Debug, Clone)]
pub struct RemoteUser {
    /// The SID of the server the user is on.
    pub server_sid: String,
    /// The user's network-wide id.
    pub uid: String,
    /// Nickname.
    pub nick: String,
    /// Username / ident.
    pub user: String,
    /// Host (possibly cloaked).
    pub host: String,
    /// Account, if authenticated.
    pub account: Option<String>,
    /// Real name.
    pub realname: String,
    /// Away message, if the user is away (synced over S2S).
    pub away: Option<String>,
    /// Whether the user is an IRC operator (umode `+o`, synced over S2S) —
    /// remote WHOIS shows 313, and oper-only visibility rules need it.
    pub oper: bool,
    /// Umode `+i` (invisible), synced over S2S.
    pub invisible: bool,
    /// Umode `+B` (bot-mode), synced over S2S — remote WHOIS shows `RPL_WHOISBOT`.
    pub bot: bool,
    /// Umode `+R`, synced over S2S: takes private messages from people with
    /// an account only.
    pub only_accounts: bool,
    /// The bot of a plugin of its server (`+S` between servers): `+R` does
    /// not hold it back.
    pub of_server: bool,
    /// The epoch the user has here (see `Server::remote_epochs`), set when
    /// it is listed: whoever has its uid after its server restarted has
    /// another. Leave it empty when announcing a user.
    pub epoch: String,
}

impl RemoteUser {
    /// `nick!user@host` hostmask.
    #[must_use]
    pub fn hostmask(&self) -> String {
        format!("{}!{}@{}", self.nick, self.user, self.host)
    }

    /// Whether `+R` keeps the private messages of this user from others.
    #[must_use]
    pub fn is_guest(&self) -> bool {
        self.account.is_none() && !self.oper && !self.of_server
    }

    fn umodes(&self) -> Option<String> {
        umode_flags(&[
            (self.oper, 'o'),
            (self.invisible, 'i'),
            (self.bot, crate::command::BOT_UMODE),
            (self.only_accounts, crate::command::ONLY_ACCOUNTS_UMODE),
            (self.of_server, OF_SERVER_UMODE),
        ])
    }
}

/// The account, the bot and the oper flag, and the ID of the user a relayed
/// message is from (none of them for a server).
fn remote_user_meta(user: Option<&RemoteUser>) -> (Option<String>, bool, bool, Option<String>) {
    user.map_or((None, false, false, None), |user| {
        (
            user.account.clone(),
            user.bot,
            user.oper,
            Some(user.uid.clone()),
        )
    })
}

/// A random value for [`Server::boot_id`]; falls back to the start time
/// (still distinct across restarts) without entropy.
fn boot_id() -> String {
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        bytes = now_millis().to_le_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The longest link line (including CRLF) a native peer accepts.
pub const LINK_LINE_LIMIT: usize = 16_384;

/// The longest piece of an encryption handshake in one `SKDATA` line.
const LINK_KEY_PIECE: usize = 12_000;

/// The recipients of an encryption handshake in one `SKMAIL` line, in bytes.
const LINK_KEY_RECIPIENTS: usize = 12_000;

/// Encryption handshakes sent in a burst, in bytes: a client whose device
/// misses an older one asks the sender to start again.
const MAX_BURST_KEY_MAIL: usize = 8 * 1024 * 1024;

/// A mailbox entry as link lines: `SKMAIL` (several if its recipients do not
/// fit one), then its content in pieces.
fn key_mail_lines(
    mail: &crate::mailbox::Mail,
    recipients: &[crate::mailbox::Device],
) -> Vec<Bytes> {
    use crate::s2s::LinkMessage;
    let mut lists = vec![String::new()];
    for name in recipients.iter().map(crate::mailbox::device_name) {
        match lists.last_mut() {
            Some(list) if list.is_empty() => *list = name,
            Some(list) if list.len() + 1 + name.len() <= LINK_KEY_RECIPIENTS => {
                list.push(' ');
                list.push_str(&name);
            }
            _ => lists.push(name),
        }
    }
    let mut lines: Vec<Bytes> = lists
        .into_iter()
        .map(|recipients| {
            LinkMessage::KeyMail {
                id: mail.id.clone(),
                time_ms: mail.time_ms,
                sender: mail.sender.clone(),
                recipients,
            }
            .to_line()
        })
        .collect();
    let mut rest: &str = &mail.content;
    loop {
        // The content is base64url: any cut is a character boundary.
        let (piece, after) = rest.split_at_checked(LINK_KEY_PIECE).unwrap_or((rest, ""));
        rest = after;
        lines.push(
            LinkMessage::KeyMailData {
                id: mail.id.clone(),
                last: rest.is_empty(),
                piece: piece.to_owned(),
            }
            .to_line(),
        );
        if rest.is_empty() {
            return lines;
        }
    }
}

fn key_ack_line(device: &crate::mailbox::Device, ids: &[String]) -> Bytes {
    crate::s2s::LinkMessage::KeyMailAck {
        device: crate::mailbox::device_name(device),
        ids: ids.join(" "),
    }
    .to_line()
}

/// Free queue slots a link's read loop waits for on every other link before
/// it applies its next line (see [`Server::room_on_other_links`]): more than
/// one inbound line ever fans out into.
pub const LINK_ROOM_LINES: usize = 64;

/// How long a read loop waits for another link's queue to drain before it
/// treats that link as stalled.
pub const LINK_ROOM_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// How often a producer waiting for room on a link's queue looks again. It
/// polls rather than queueing for permits: a waiting `reserve_many` keeps
/// each slot it is handed, so a block waiting for room would starve every
/// other producer, whose ordinary sends would then find the queue full and
/// close a link that is still draining.
pub(crate) const LINK_ROOM_POLL: std::time::Duration = std::time::Duration::from_millis(5);

/// A handle to a linked peer server: its identity plus a channel to its writer.
#[derive(Debug, Clone)]
pub struct LinkHandle {
    /// The peer's SID.
    pub sid: String,
    /// The peer's server name.
    pub name: String,
    /// The peer's description (from its `SERVER` line).
    pub description: String,
    tx: mpsc::Sender<Bytes>,
    /// Fired to ask the link's read loop to stop (operator `SQUIT`). Shared with
    /// the loop, which selects on it alongside the socket.
    shutdown: Arc<Notify>,
    /// A TS6 bridge: it cannot carry ferrix extensions such as call frames.
    pub ts6: bool,
    /// The send queue overflowed: the link is closing.
    overflowed: Arc<AtomicBool>,
    /// An operator closed the link (`SQUIT`): it goes at once, without
    /// waiting for room for what it leaves behind.
    squit: Arc<AtomicBool>,
    /// The peer has sent its whole burst (its end is a `PING`).
    burst_done: Arc<AtomicBool>,
    /// The peer says of a topic how old its channel is, and gives it up with
    /// the channel (since 1.17; known once `burst_done`).
    topic_ts: Arc<AtomicBool>,
    /// Modes of users the peer has not introduced yet: see
    /// [`Server::keep_early_umodes`].
    early_umodes: Arc<Mutex<HashMap<String, String>>>,
    /// Topic and mode changes the peer may not have seen yet.
    unseen: Arc<Mutex<crate::crossing::Unseen>>,
    /// Multi-link reservations in progress on this queue (see
    /// [`hold_on_all`]): slots they take may be given back at once.
    tentative: Arc<AtomicUsize>,
    /// Bumped each time a multi-link reservation gives slots back, before
    /// it stops counting in `tentative`: a send that found the queue full
    /// tells from it that room may have come free since.
    given_back: Arc<AtomicU64>,
    /// Held by whoever queues a block on this link, from the look at its
    /// room until the block is queued (see [`LinkRoom`]) or its slots are
    /// held (see [`Self::hold`], [`hold_on_all`]): two blocks that each
    /// found room for themselves cannot both fill it.
    gate: Arc<tokio::sync::Mutex<()>>,
    /// Slots a [`LinkRoom`] holds here, for the lines the task holding it
    /// queues (see [`Self::queue`]): other producers find them taken.
    reserved: Arc<Mutex<Option<Reserved>>>,
    /// Test checkpoint: how often a send found the queue full while a
    /// reservation was tentative, and waited.
    #[cfg(test)]
    tentative_waits: Arc<AtomicUsize>,
    /// Test checkpoint: called in [`Self::send`] once it finds the queue
    /// full (`"full"`) and before it looks again (`"retry"`).
    #[cfg(test)]
    send_hook: SendHook,
    /// Test checkpoint: called in [`Server::room_on_links_for`] before it
    /// takes a room's slots (`"room"`) and before it holds them as the
    /// room (`"reserved"`).
    #[cfg(test)]
    room_hook: SendHook,
}

/// `text` in pieces of at most `max` bytes, cut between characters.
fn split_utf8(text: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = text;
    while rest.len() > max {
        let mut cut = max;
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (head, tail) = rest.split_at(cut);
        out.push(head);
        rest = tail;
    }
    out.push(rest);
    out
}

/// The credentials of an account that upload tokens were issued against.
struct Credentials {
    password: Option<String>,
    fingerprints: Vec<String>,
    passkeys: Vec<Vec<u8>>,
}

impl Credentials {
    fn of(record: &crate::account::AccountRecord) -> Self {
        Self {
            password: record.password_hash.clone(),
            fingerprints: record.fingerprints.clone(),
            passkeys: record.passkeys.iter().map(|p| p.id.clone()).collect(),
        }
    }

    /// Whether `after` lost or replaced a credential of `self` (added ones
    /// and renamed passkeys do not count).
    fn lost_any(&self, after: &Self) -> bool {
        (self.password.is_some() && self.password != after.password)
            || self
                .fingerprints
                .iter()
                .any(|f| !after.fingerprints.contains(f))
            || self.passkeys.iter().any(|p| !after.passkeys.contains(p))
    }
}

#[cfg(test)]
pub(crate) type SendHookFn = Box<dyn FnMut(&str) + Send>;

/// A test hook into [`LinkHandle::send`] (see its `send_hook` field).
#[cfg(test)]
#[derive(Clone, Default)]
pub(crate) struct SendHook(pub(crate) Arc<Mutex<Option<SendHookFn>>>);

#[cfg(test)]
impl SendHook {
    pub(crate) fn call(&self, point: &str) {
        if let Some(hook) = self.0.lock().as_mut() {
            hook(point);
        }
    }

    /// [`Self::call`], but not for what the hook itself does.
    pub(crate) fn call_outer(&self, point: &str) {
        if let Some(mut hook) = self.0.try_lock()
            && let Some(hook) = hook.as_mut()
        {
            hook(point);
        }
    }
}

#[cfg(test)]
impl std::fmt::Debug for SendHook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SendHook")
    }
}

impl LinkHandle {
    /// Mark the handle as a TS6 bridge.
    #[must_use]
    pub fn bridged(mut self) -> Self {
        self.ts6 = true;
        self
    }

    /// Create a handle wrapping the writer channel.
    #[must_use]
    pub fn new(sid: String, name: String, description: String, tx: mpsc::Sender<Bytes>) -> Self {
        Self {
            sid,
            name,
            description,
            tx,
            shutdown: Arc::new(Notify::new()),
            ts6: false,
            overflowed: Arc::new(AtomicBool::new(false)),
            squit: Arc::new(AtomicBool::new(false)),
            burst_done: Arc::new(AtomicBool::new(false)),
            topic_ts: Arc::default(),
            early_umodes: Arc::default(),
            unseen: Arc::default(),
            tentative: Arc::new(AtomicUsize::new(0)),
            given_back: Arc::new(AtomicU64::new(0)),
            gate: Arc::new(tokio::sync::Mutex::new(())),
            reserved: Arc::new(Mutex::new(None)),
            #[cfg(test)]
            tentative_waits: Arc::new(AtomicUsize::new(0)),
            #[cfg(test)]
            send_hook: SendHook::default(),
            #[cfg(test)]
            room_hook: SendHook::default(),
        }
    }

    /// Queue bytes to the peer (best-effort). An empty buffer — what a frame
    /// about a server-local `&` channel serialises to — is never sent.
    ///
    /// A peer that cannot keep up — its queue is full — loses the link,
    /// as a client loses its connection (SendQ exceeded): a line silently
    /// dropped (a ban decision, a quit) would leave the peer's state wrong
    /// for good, while a relinked peer is resynchronised by its burst.
    pub fn send(&self, bytes: Bytes) {
        self.queue(bytes);
    }

    /// [`Self::send`], saying whether the line was queued (`false`: not
    /// sendable, or the queue was full and the link is closing).
    pub fn queue(&self, bytes: Bytes) -> bool {
        let change = self.change_in(&bytes);
        let queued = self.queue_line(bytes);
        if queued {
            self.note_change(change);
        }
        queued
    }

    /// The topic or mode change `line` tells a peer that can be asked
    /// whether it has seen it (a TS6 server settles such changes its own
    /// way).
    fn change_in(&self, line: &Bytes) -> Option<crate::s2s::LinkMessage> {
        let is_change = [&b"SMODE "[..], b"STOPIC ", b"@ts="]
            .iter()
            .any(|start| line.starts_with(start));
        if self.ts6 || !is_change {
            return None;
        }
        crate::link::parse_line(line)
    }

    /// `change` was queued: keep it until the peer has seen it.
    fn note_change(&self, change: Option<crate::s2s::LinkMessage>) {
        use crate::s2s::LinkMessage;
        let (channel, changes) = match &change {
            Some(
                change @ (LinkMessage::Stopic { channel, .. } | LinkMessage::Smode { channel, .. }),
            ) => (channel, crate::crossing::changes_of(change)),
            _ => return,
        };
        let mut unseen = self.unseen.lock();
        unseen.told(channel, changes);
        self.ask(&mut unseen);
    }

    /// Ask the peer whether it has seen the changes it was told, if there is
    /// plenty of room. The question is no line anybody counted on: it must not
    /// take the last slots, or one held for a block, and close a link that is
    /// only busy. So it may have to wait for the next change or `PONG`; until
    /// then more changes count as crossed than were, and are settled for
    /// nothing. Under the lock of `unseen`: the question goes out after every
    /// change it covers, and before any other question.
    fn ask(&self, unseen: &mut crate::crossing::Unseen) {
        let Some(token) = unseen.question() else {
            return;
        };
        let line = crate::s2s::LinkMessage::Ping {
            token,
            topic_ts: false,
        }
        .to_line();
        let mut reserved = self.reserved.lock();
        let sent = match reserved.as_mut() {
            // Behind the lines that wait, some of which it may be about.
            Some(room) if !room.behind.is_empty() => {
                let roomy = room.behind.len() * 2 < self.tx.max_capacity();
                if roomy {
                    room.behind.push_back(line);
                }
                roomy
            }
            _ => self.tx.capacity() * 2 >= self.tx.max_capacity() && self.tx.try_send(line).is_ok(),
        };
        if sent {
            unseen.asked();
        }
    }

    /// Whether a topic goes with its channel here if that proves to be the
    /// younger one, as its modes do. Not with a peer from before 1.17, which
    /// keeps it (and may have passed on an age another server gave). Nor until
    /// the peer has read our burst: that brings two channels together which
    /// were both in use, and the topic set last stays.
    fn goes_by_topic_ts(&self) -> bool {
        self.topic_ts.load(Ordering::SeqCst) && self.unseen.lock().has_seen_burst()
    }

    /// The peer answered a `PING`.
    pub fn answered(&self, own_sid: &str, token: &str) {
        let mut unseen = self.unseen.lock();
        if token == own_sid {
            // The one our burst ends with.
            unseen.burst_seen();
        } else {
            unseen.answered(token);
        }
        self.ask(&mut unseen);
    }

    fn queue_line(&self, bytes: Bytes) -> bool {
        if !self.sendable(&bytes) {
            return false;
        }
        // A block whose room is held here goes into that room; while
        // another's room is held, a line that does not fit waits for it.
        let bytes = match self.queue_by_room(bytes) {
            Ok(queued) => return queued,
            Err(bytes) => bytes,
        };
        let mut bytes = bytes;
        // Slots a multi-link reservation holds for a moment may be given
        // back: while one is pending, wait for it to finish (it does not
        // wait itself); once none is, look again if any gave slots back
        // since the last look. The queue is full only when it is full with
        // no reservation pending and none given back meanwhile: a
        // reservation bumps `given_back` before it stops counting in
        // `tentative`, so a give-back is never missed between the two.
        let mut seen = self.given_back.load(Ordering::SeqCst);
        loop {
            match self.tx.try_send(bytes) {
                Err(mpsc::error::TrySendError::Full(back)) => {
                    #[cfg(test)]
                    self.send_hook.call("full");
                    if self.tentative.load(Ordering::SeqCst) > 0 {
                        #[cfg(test)]
                        self.tentative_waits.fetch_add(1, Ordering::SeqCst);
                        std::thread::yield_now();
                        bytes = back;
                    } else {
                        // None pending now: slots taken for a room are held
                        // as it by now (it stops being pending only then),
                        // and the line waits behind it (see
                        // `queue_by_room`); or given back, and counted.
                        let back = match self.queue_by_room(back) {
                            Ok(queued) => return queued,
                            Err(back) => back,
                        };
                        let now = self.given_back.load(Ordering::SeqCst);
                        if now == seen {
                            self.overflow();
                            return false;
                        }
                        seen = now;
                        bytes = back;
                    }
                    #[cfg(test)]
                    self.send_hook.call("retry");
                }
                Err(mpsc::error::TrySendError::Closed(_)) => return false,
                Ok(()) => return true,
            }
        }
    }

    /// Queue `bytes` by way of a [`LinkRoom`] held here: into one of its
    /// slots if the caller holds it; if another does, behind it when the
    /// queue has no room besides (or lines already wait there, to keep
    /// their order): the slots it holds may yet come back unused, so a
    /// queue full of them is not a queue that stopped draining. `Err` when
    /// no room is held, or the line can go in as usual.
    fn queue_by_room(&self, bytes: Bytes) -> Result<bool, Bytes> {
        let mut reserved = self.reserved.lock();
        let Some(room) = reserved.as_mut() else {
            return Err(bytes);
        };
        if room.holder == Holder::current() {
            return match room.permits.pop() {
                Some(permit) => {
                    permit.send(bytes);
                    Ok(true)
                }
                None => Err(bytes),
            };
        }
        let bytes = if room.behind.is_empty() {
            match self.tx.try_send(bytes) {
                Ok(()) => return Ok(true),
                Err(mpsc::error::TrySendError::Closed(_)) => return Ok(false),
                Err(mpsc::error::TrySendError::Full(back)) => back,
            }
        } else {
            bytes
        };
        if room.behind.len() >= self.tx.max_capacity() {
            // As many waiting as the queue holds: it is not draining.
            drop(reserved);
            self.overflow();
            return Ok(false);
        }
        room.behind.push_back(bytes);
        Ok(true)
    }

    /// Give back the slots a [`LinkRoom`] held here, then queue the lines
    /// that waited behind it.
    fn release_room(&self) {
        let mut reserved = self.reserved.lock();
        let Some(room) = reserved.take() else {
            return;
        };
        drop(room.permits);
        self.given_back.fetch_add(1, Ordering::SeqCst);
        for line in room.behind {
            match self.tx.try_send(line) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Closed(_)) => return,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    drop(reserved);
                    self.overflow();
                    return;
                }
            }
        }
    }

    /// The queue is full: close the link (once).
    fn overflow(&self) {
        if !self.overflowed.swap(true, Ordering::SeqCst) {
            tracing::warn!(event = "link.sendq_exceeded", peer = %self.name, "closing the link: its send queue is full");
            self.request_close();
        }
    }

    /// Queue `lines` as one block: wait (up to [`LINK_ROOM_WAIT`]) until
    /// the queue has room for all of them, then fill that room at once, so
    /// no other producer's line lands in between. A queue that does not
    /// drain in time is stalled: the lines then go through [`Self::send`],
    /// which closes the link once its queue is full.
    pub async fn send_reserved(&self, lines: &[Bytes]) {
        let count = lines.iter().filter(|b| self.sendable(b)).count();
        let held = self.hold(count).await;
        self.fill(held, lines);
    }

    /// Hold `lines` queue slots (fewer if the queue is smaller), waiting up
    /// to [`LINK_ROOM_WAIT`] for them to be free together. Nothing is held
    /// while waiting (see [`LINK_ROOM_POLL`]), so other producers keep
    /// using the queue. `None` when nothing is needed, the link is gone, or
    /// the queue did not drain in time.
    pub async fn hold(&self, lines: usize) -> Option<mpsc::PermitIterator<'_, Bytes>> {
        let lines = lines.min(self.tx.max_capacity());
        if lines == 0 {
            return None;
        }
        // Not while a block that found room is still being queued; that
        // wait counts against the bound of the whole wait.
        let deadline = tokio::time::Instant::now() + LINK_ROOM_WAIT;
        let Ok(_gate) = tokio::time::timeout_at(deadline, self.gate.lock()).await else {
            tracing::warn!(event = "link.backpressure_timeout", peer = %self.name, "a link is not draining its send queue");
            return None;
        };
        loop {
            match self.tx.try_reserve_many(lines) {
                Ok(permits) => return Some(permits),
                Err(mpsc::error::TrySendError::Closed(())) => return None,
                Err(mpsc::error::TrySendError::Full(())) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(event = "link.backpressure_timeout", peer = %self.name, "a link is not draining its send queue");
                return None;
            }
            tokio::time::sleep(LINK_ROOM_POLL).await;
        }
    }

    /// Queue `lines` into the slots `held` (see [`Self::hold`]), in order;
    /// what does not fit goes through [`Self::send`]. Unused slots are
    /// freed.
    pub fn fill(&self, held: Option<mpsc::PermitIterator<'_, Bytes>>, lines: &[Bytes]) {
        let mut held = held;
        for line in lines.iter().filter(|b| self.sendable(b)) {
            match held.as_mut().and_then(Iterator::next) {
                Some(permit) => {
                    permit.send(line.clone());
                    self.note_change(self.change_in(line));
                }
                None => self.send(line.clone()),
            }
        }
    }

    /// Whether `bytes` may go to the peer at all.
    fn sendable(&self, bytes: &Bytes) -> bool {
        if bytes.is_empty() {
            return false;
        }
        // A line the peer would reject would close the link: drop it (and
        // say so) instead. Nothing we originate gets near this; a relay of
        // an oversized line must not take the link down.
        if bytes.len() > LINK_LINE_LIMIT {
            tracing::warn!(event = "link.line_too_long", peer = %self.name, bytes = bytes.len(), "dropping a link line longer than the peer accepts");
            return false;
        }
        true
    }

    /// Wait until the send queue has room for `lines` more lines. A closed
    /// link counts as room (its lines go nowhere anyway).
    pub async fn room_for(&self, lines: usize) {
        // A probe larger than the whole queue cannot be met: no wait.
        // Polled, not reserved: see [`LINK_ROOM_POLL`].
        if lines > self.tx.max_capacity() {
            return;
        }
        while self.tx.capacity() < lines && !self.tx.is_closed() {
            tokio::time::sleep(LINK_ROOM_POLL).await;
        }
    }

    /// Ask the link's read loop to stop (local `SQUIT`); the loop then unwinds
    /// through the usual `drop_link` netsplit path.
    pub fn request_close(&self) {
        self.shutdown.notify_one();
    }

    /// An operator closes the link: [`Self::request_close`], and what it
    /// leaves behind goes out without waiting for room (see
    /// [`Server::end_link`]).
    pub fn squit(&self) {
        self.squit.store(true, Ordering::SeqCst);
        self.request_close();
    }

    /// The shutdown signal to select on inside the read loop.
    #[must_use]
    pub fn shutdown_signal(&self) -> Arc<Notify> {
        self.shutdown.clone()
    }
}

/// Counts one running connection or link until it is dropped.
#[derive(Debug)]
pub struct OpenGuard(Arc<Server>);

impl Drop for OpenGuard {
    fn drop(&mut self) {
        self.0.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The gates of `links` (see [`LinkHandle`]'s `gate`), each once, taken in
/// the order of their SIDs, as everyone takes them: two takers of
/// overlapping sets cannot each hold one the other waits for.
///
/// The wait for them counts against `deadline`, the bound of the whole wait
/// for room: past it, `None`, and the gates taken so far are let go.
async fn lock_gates(
    links: &[LinkHandle],
    deadline: tokio::time::Instant,
) -> Option<Vec<tokio::sync::OwnedMutexGuard<()>>> {
    let mut gates: Vec<(&str, &Arc<tokio::sync::Mutex<()>>)> =
        links.iter().map(|l| (l.sid.as_str(), &l.gate)).collect();
    gates.sort_by(|a, b| a.0.cmp(b.0));
    gates.dedup_by(|a, b| a.0 == b.0);
    let mut held = Vec::with_capacity(gates.len());
    for (_, gate) in gates {
        match tokio::time::timeout_at(deadline, gate.clone().lock_owned()).await {
            Ok(guard) => held.push(guard),
            Err(_) => {
                tracing::warn!(
                    event = "link.backpressure_timeout",
                    "a block's wait for a link's room is over"
                );
                return None;
            }
        }
    }
    Some(held)
}

/// Room for a block of lines on some links, found by
/// [`Server::room_on_links_for`]: it stays theirs while this is held. Keep
/// it until the block is queued; nothing that takes a link's gate (a
/// reservation, another wait for room) may run meanwhile.
///
/// The room is held as queue slots, which only the lines its holder queues
/// fill: a producer that only looks at the room first (a link's reader,
/// see [`Server::room_on_other_links`]) finds it taken. The holder is the
/// task (and thread) that found it; it queues the block without awaiting
/// anything in between.
#[must_use = "the room is only kept while this is held"]
#[derive(Debug)]
pub struct LinkRoom {
    links: Vec<LinkHandle>,
    _gates: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

impl Drop for LinkRoom {
    fn drop(&mut self) {
        // Slots left over go back before the gates open, and the lines that
        // waited behind them go out.
        for link in &self.links {
            link.release_room();
        }
    }
}

/// Queue slots a [`LinkRoom`] holds on one link, and who may fill them.
#[derive(Debug)]
struct Reserved {
    holder: Holder,
    permits: Vec<mpsc::OwnedPermit<Bytes>>,
    /// Lines other producers sent while the slots were held and the queue
    /// had no room besides: queued once they are given back.
    behind: std::collections::VecDeque<Bytes>,
}

/// The task and thread running now: the code that found a [`LinkRoom`]
/// queues its block before it awaits anything, so on the same thread, in
/// the same task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Holder {
    thread: std::thread::ThreadId,
    task: Option<tokio::task::Id>,
}

impl Holder {
    fn current() -> Self {
        Self {
            thread: std::thread::current().id(),
            task: tokio::task::try_id(),
        }
    }
}

/// Hold `lines` queue slots on every link in `links` at once (fewer on a
/// queue smaller than that). It waits, holding nothing, until all of them
/// have room together, then takes the slots on each without a pause in
/// between: a slot held on one link while waiting for another would not
/// drain, and that link's other lines could find its queue full and close
/// it. A link that is gone gets `None`; past [`LINK_ROOM_WAIT`] the links
/// with room are held and the stalled ones get `None` (their lines then go
/// through [`LinkHandle::send`]).
async fn hold_on_all(
    links: &[LinkHandle],
    lines: usize,
) -> Vec<Option<mpsc::PermitIterator<'_, Bytes>>> {
    let want = |l: &LinkHandle| lines.min(l.tx.max_capacity());
    // Not while a block that found room is still being queued; that wait
    // counts against the bound of the whole wait. Past it, nothing is held.
    let deadline = tokio::time::Instant::now() + LINK_ROOM_WAIT;
    let Some(_gates) = lock_gates(links, deadline).await else {
        return links.iter().map(|_| None).collect();
    };
    loop {
        let timed_out = tokio::time::Instant::now() >= deadline;
        let ready = links
            .iter()
            .all(|l| want(l) == 0 || l.tx.is_closed() || l.tx.capacity() >= want(l));
        if ready || timed_out {
            // Slots taken here may be given back below: a send that finds
            // the queue full meanwhile waits for that (see
            // [`LinkHandle::send`]) instead of closing the link.
            for l in links {
                l.tentative.fetch_add(1, Ordering::SeqCst);
            }
            let mut held: Vec<_> = links
                .iter()
                .map(|l| match want(l) {
                    0 => None,
                    n => l.tx.try_reserve_many(n).ok(),
                })
                .collect();
            // Another producer may have taken room since the check: if a
            // live link missed out, let all go and wait again.
            let missed = links
                .iter()
                .zip(&held)
                .any(|(l, h)| want(l) > 0 && h.is_none() && !l.tx.is_closed());
            if missed && !timed_out {
                held.clear();
                for l in links {
                    l.given_back.fetch_add(1, Ordering::SeqCst);
                }
            }
            for l in links {
                l.tentative.fetch_sub(1, Ordering::SeqCst);
            }
            if !missed || timed_out {
                if timed_out {
                    for (l, _) in links
                        .iter()
                        .zip(&held)
                        .filter(|(l, h)| want(l) > 0 && h.is_none() && !l.tx.is_closed())
                    {
                        tracing::warn!(event = "link.backpressure_timeout", peer = %l.name, "a link is not draining its send queue");
                    }
                }
                return held;
            }
        }
        tokio::time::sleep(LINK_ROOM_POLL).await;
    }
}

/// Collects a burst's lines (see [`Server::burst_lines`]) with the same
/// filter as [`LinkHandle::send`], but unbounded.
struct BurstBuf<'a> {
    handle: &'a LinkHandle,
    lines: std::cell::RefCell<Vec<Bytes>>,
}

impl BurstBuf<'_> {
    fn send(&self, bytes: Bytes) {
        if self.handle.sendable(&bytes) {
            self.lines.borrow_mut().push(bytes);
        }
    }
}

/// A server elsewhere in the network — not directly linked to us, but reachable
/// through a peer. Learned from `SSERVER` topology introductions; used for
/// cycle detection (a link or introduction naming an already-known server is
/// refused) and for splitting whole subtrees on `SQUIT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteServer {
    /// The server's SID.
    pub sid: String,
    /// The server's name.
    pub name: String,
    /// SID of the server it is connected to (its parent in the link tree).
    pub uplink: String,
    /// The server's description.
    pub description: String,
}

/// Why a channel rename was refused (draft/channel-rename).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameError {
    /// The source channel does not exist.
    NoSuchChannel,
    /// The target name is already taken by another channel.
    NameInUse,
}

/// The reason of an `SBAN -` that ends only its setter's G-Line on the mask.
pub const GLINE_BY_SETTER: &str = "by-setter";

/// The names (folded) of the `[[accounts]]`.
#[derive(Debug, Default)]
struct ConfigAccounts {
    now: HashSet<String>,
    /// When each was taken out last, counted in [`Self::removals`]. (Kept if
    /// it is back: that does not bring its earlier logins back.)
    removed: HashMap<String, u64>,
    removals: u64,
}

/// The whole mutable server: the two registries plus identity.
#[derive(Debug)]
pub struct Server {
    /// A weak handle on this server, so `&self` paths that must spawn tasks
    /// (plugin HTTP requests, link dials) can obtain an `Arc`.
    self_ref: Weak<Server>,
    /// Server identity / policy.
    pub info: ServerInfo,
    /// Authentication material for SASL.
    pub accounts: AccountStore,
    /// Which accounts the configuration has, and had.
    config_accounts: RwLock<ConfigAccounts>,
    /// IRC-operator credentials (name → Argon2 password), verified by `OPER`.
    pub opers: AccountStore,
    /// Server-side message history for `chathistory`.
    pub history: History,
    /// Runtime metrics counters.
    pub metrics: Metrics,
    /// Live message-of-the-day (swappable by `REHASH`).
    motd: RwLock<Vec<String>>,
    /// Path of the config file, for `REHASH`.
    config_path: Mutex<Option<PathBuf>>,
    /// Registered and registering clients, keyed by folded nickname.
    clients: DashMap<String, Arc<ClientEntry>>,
    /// Secondary index of local clients by their stable numeric id, so lookups
    /// by id (e.g. an inbound S2S KILL) are O(1) rather than a full scan.
    /// Populated when a client first claims a nick; removed on disconnect.
    by_id: DashMap<u64, Arc<ClientEntry>>,
    /// Channels, keyed by folded name.
    channels: DashMap<String, Arc<ChannelEntry>>,
    /// Live connection count per source IP (connection throttling).
    ip_conns: DashMap<IpAddr, u32>,
    /// MONITOR reverse index: folded target nick → the ids of clients watching
    /// it, so on/offline transitions can notify watchers in O(watchers).
    monitors: DashMap<String, HashSet<u64>>,
    /// K-, G- and D-Lines (see [`crate::bans`]).
    pub(crate) bans: Mutex<Vec<crate::bans::ServerBan>>,
    /// The `[tls]` section last applied, for certificate reloads that do not
    /// re-read the whole file (file watch, ACME renewal).
    tls_config: RwLock<Option<crate::config::TlsConfig>>,
    /// Tells the ACME manager that `REHASH` applied a `[tls]` section.
    pub(crate) tls_changed: tokio::sync::Notify,
    /// Serializes `REHASH` and TLS-only reloads (file watch, ACME), so a
    /// reload that read the `[tls]` section before a `REHASH` cannot install
    /// that stale policy after it.
    tls_reload: Mutex<()>,
    /// The message-search index (`soju.im/search`), attached with persistence.
    search: OnceLock<Arc<crate::search::SearchIndex>>,
    /// Self-registration policy (`[account_registration]`).
    pub registration: crate::verify::Registration,
    /// DNS blocklist checks (`[dnsbl]`).
    pub dnsbl: crate::dnsbl::Dnsbl,
    /// Host names of clients (`[dns]`).
    pub host_names: crate::rdns::HostNames,
    /// Proxies that name the client behind a connection (`[proxy]`).
    pub proxies: crate::proxy::Proxies,
    /// Plugin-owned bot pseudo-clients.
    pub bots: crate::bot::Bots,
    /// The bots of each channel, and who is told of them.
    pub bot_lists: crate::botlist::BotLists,
    /// `[multiclient]` policy.
    multiclient: RwLock<crate::config::MulticlientConfig>,
    /// Call signalling policy and tracked calls (`[calls]`).
    pub calls: crate::calls::Calls,
    /// The E2EE key directory (`[e2ee]`).
    pub keys: crate::e2ee::KeyDirectory,
    /// End-to-end encryption handshakes waiting for their devices.
    pub mailbox: crate::mailbox::Mailbox,
    /// Web Push subscriptions and the VAPID key (`[webpush]`).
    pub webpush: crate::webpush::WebPush,
    /// Previews of the links in channel messages (`[link_previews]`).
    pub previews: crate::preview::Previews,
    /// The check for newer releases (`[updates]`).
    pub updates: crate::update::Updates,
    /// Reports to a directory service (`[reporting]`).
    pub reporting: crate::reporting::Reporting,
    /// The passkey relying party (`[passkeys]`).
    pub passkeys: crate::passkey::Passkeys,
    /// The services that check central logins (`[external_auth]`).
    pub external: crate::external::ExternalAuth,
    /// Bearer tokens for the web upload endpoint (`ACCOUNT TOKEN`).
    pub web_tokens: crate::passkey::WebTokens,
    /// Failed-authentication throttle per source network (SASL, OPER,
    /// VERIFY, web and admin logins), see [`crate::authlimit`].
    pub auth_throttle: crate::authlimit::AuthThrottle,
    /// Failed-login windows of HTTP uploads (Basic/bearer): kept apart
    /// from [`Server::auth_throttle`] because behind a reverse proxy every
    /// upload shares the proxy's address.
    pub web_auth_throttle: crate::authlimit::AuthThrottle,
    /// File uploads (`[filehost]`), set at startup when enabled.
    pub filehost: std::sync::OnceLock<Arc<crate::filehost::FileHost>>,
    /// Runtime setting overrides and where they persist.
    overrides: RwLock<crate::overrides::Overrides>,
    overrides_path: RwLock<Option<PathBuf>>,
    /// The config-file values of the switchable settings.
    toggle_base: RwLock<crate::overrides::Base>,
    /// Whether self-registration (`REGISTER`) is open.
    registration_open: AtomicBool,
    /// Highest local / global user counts seen (LUSERS `max`).
    user_peaks: (
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicUsize,
    ),
    /// `[multiclient] rejoin`: folded account → channels it was in.
    account_channels: DashMap<String, crate::chanreg::AccountChannels>,
    /// Nick holds and account nick reservation (`[nicks]`).
    pub nicks: crate::nickhold::NickGuard,
    /// RFC 2812 services: authorised definitions and registered services.
    pub services: crate::service::ServiceRegistry,
    /// Set by `ferrixd ctl drain`: new connections are refused while the
    /// existing ones are asked to move elsewhere.
    draining: AtomicBool,
    /// Where a drain stands (`DRAIN_*`), for `ctl drain-status`.
    drain_phase: std::sync::atomic::AtomicU8,
    /// `failed` persistence operations when the drain began, so the drain
    /// reports only failures that happened during it.
    drain_failed_base: AtomicU64,
    /// Wakes `ctl drain-wait` callers when the drain phase changes.
    drain_changed: tokio::sync::Notify,
    /// The SQLite database path, when persistence is on (`ctl backup`).
    persistence_path: OnceLock<PathBuf>,
    /// Set by `RESTART`: after the graceful shutdown the process re-executes
    /// itself instead of exiting.
    restart: AtomicBool,
    /// Linked peer servers, keyed by SID (S2S).
    links: DashMap<String, LinkHandle>,
    /// Held while a change that other links must see in order is applied
    /// and queued for relay (see [`Server::relay_ordered`]).
    relay_order: parking_lot::Mutex<()>,
    /// Channels that were just dropped, by folded name: a user of a linked
    /// server may have joined one before that server heard that it is empty
    /// (see [`Server::settle_older_channel`]).
    reaped: parking_lot::Mutex<ReapedChannels>,
    /// Multiline messages whose lines went out, waiting for their
    /// history order to commit (see [`Server::multiline_commits_waiting`]).
    commits_waiting: AtomicUsize,
    /// Test checkpoint: how often a step found [`Self::relay_ordered`]
    /// taken and waited for it.
    #[cfg(test)]
    pub(crate) relay_waits: AtomicUsize,
    /// Test hook into [`Self::remote_batch_open`]: `"found"` once it has
    /// found the channel, before it reads its registration;
    /// `"registration"` once it has read it. And into the end of an open
    /// message: `"sender"` once its sender is looked up, `"ordered"` once
    /// the order of its history is held, `"settled"` once sender and history
    /// are settled.
    #[cfg(test)]
    open_hook: SendHook,
    /// Test hook into places that something else can come in between.
    /// Telling a client about `draft/ACCOUNTREQUIRED`, once the setting is
    /// read: `"list"` for the whole `ISUPPORT` list, `"read"` for a
    /// correction. `"register"`: a connection registers, its login was looked
    /// at. `"attach"`: it is about to become another device of a user.
    /// `"command"`: a command is about to run. `"detach"`: an always-on user
    /// is about to be without a connection. `"login"`: a login is about
    /// to count. `"dropped"`: an account is deleted, its logins are not
    /// ended yet. `"code"`: a verification code was right, the account is
    /// about to be verified.
    #[cfg(test)]
    pub(crate) race_hook: SendHook,
    /// Which directly-connected peer each network SID is reachable through
    /// (`sid` → `peer_sid`). Populated as servers announce themselves; used to
    /// reject a peer that tries to speak for a SID it does not route (S2S
    /// origin enforcement — see [`Server::route_authorize`]).
    remote_routes: DashMap<String, String>,
    /// The `netjoin` batch of each directly-linked peer whose burst is still
    /// arriving (IRCv3 netsplit/netjoin batch types); closed at the peer's
    /// end-of-burst `PING` or when the link drops.
    net_joins: DashMap<String, Arc<crate::deliver::NetBatch>>,
    /// Servers beyond our direct peers (multi-hop topology), keyed by SID.
    /// Kept in sync by `SSERVER` introductions and `SQUIT` splits; consulted to
    /// refuse links and introductions that would close a cycle.
    remote_servers: DashMap<String, RemoteServer>,
    /// Connections and links with a running task (see [`OpenGuard`]).
    open: AtomicUsize,
    /// Set to the reason once the server stops.
    closing: tokio::sync::watch::Sender<Option<String>>,
    nick_change_limit: RwLock<(usize, u64)>,
    admin_info: RwLock<[Option<String>; 3]>,
    /// Users on linked servers, keyed by folded nickname (S2S).
    remote_users: DashMap<String, RemoteUser>,
    /// Multiline messages relayed from peers (`SMULTI`), by msgid, collected
    /// until they are complete.
    remote_batches: Mutex<HashMap<String, RemoteBatch>>,
    /// The line msgids recent local multiline messages were relayed under,
    /// by batch msgid: a REDACT of the batch also names them, for linked
    /// servers older than 1.9.1 that stored the lines one by one.
    relayed_lines: Mutex<RelayedLines>,
    /// Channels recently renamed, by an earlier name (see
    /// [`Server::remote_redact`]).
    renamed_channels: Mutex<RenamedChannels>,
    /// Orders, per conversation, a message's commit against a redaction of
    /// it: see [`Server::history_order`].
    history_order: Box<[Mutex<()>]>,
    /// Secondary index of remote users by UID → folded nick, so uid lookups are
    /// O(1). Kept consistent via [`Server::remote_insert`] /
    /// [`Server::remote_remove_by_uid`].
    remote_by_uid: DashMap<String, String>,
    /// A random value per remote user, drawn when its uid first appears and
    /// dropped when it leaves: a remote server's uids restart with that
    /// server, so the uid alone would hand a guest's direct-message history
    /// here to the next guest that gets the same uid (see
    /// [`Server::dm_identity`]).
    remote_epochs: DashMap<String, String>,
    /// Secondary index of remote users' channel memberships (uid → folded
    /// channel names), so a remote quit or nick change touches only that user's
    /// channels instead of scanning every channel (O(channels-of-user), not
    /// O(all channels) — the difference matters on a netsplit).
    remote_channels: DashMap<String, HashSet<String>>,
    /// Registered channels, keyed by folded name.
    registered_channels: DashMap<String, RegisteredChannel>,
    /// Each registration's identity here (by folded name, following a
    /// rename): a channel registered anew under a dropped one's name is
    /// another registration.
    registration_ids: DashMap<String, u64>,
    /// The last identity handed out in `registration_ids`.
    last_registration: AtomicU64,
    /// Persistent store for channel registrations (attached if configured).
    chanreg: OnceLock<ChanRegStore>,
    /// Serializes account saves with each other and with `drop_account`: a
    /// record is read and written under it, so saves reach the store in the
    /// order their snapshots were taken, and none can bring back an account
    /// dropped after its snapshot.
    account_io: parking_lot::Mutex<()>,
    /// Held from a change of the mailbox until it is in the database: an
    /// acknowledgement must not be overtaken by the save of what it deletes.
    key_mail_io: parking_lot::Mutex<()>,
    /// Network account drops this server applied but could not delete from
    /// its store yet (folded name → the dropped account): retried by housekeeping, and only ever for that registration.
    pending_account_deletes: DashMap<String, crate::account::AccountRecord>,
    /// Held (write) by a channel rename from moving the history to the new
    /// name until the old name is gone; held (read) while a channel message
    /// is recorded, so none lands under the old name after its history moved.
    history_move: RwLock<()>,
    /// WebAssembly plugin host (attached if configured).
    plugins: OnceLock<crate::plugin::PluginHost>,
    /// Hot-swappable server-side TLS config, so `REHASH` can reload the
    /// certificate/key without a restart. Attached at startup when TLS listeners
    /// are wired up.
    tls: OnceLock<Arc<crate::tls::SharedServerTls>>,
    /// Monotonic id source for clients.
    next_id: AtomicU64,
    /// Random per-process value that tells this run's client ids from those
    /// of an earlier run (ids restart at 1): see [`Server::dm_identity`].
    boot_id: String,
    /// Startup time (Unix seconds), for `STATS u`.
    started_at: u64,
    /// Recently-departed identities for `WHOWAS`, newest last (bounded ring).
    whowas: Mutex<VecDeque<WhowasEntry>>,
    /// Per-operator hostmask allowlists (`OPER` → `ERR_NOOPERHOST`); an empty
    /// list means any host may use that operator block.
    /// Operator host masks by folded block name: `(display name, masks)`.
    /// Folded like the operator password store, so `OPER` and the dashboard
    /// find the same restriction for every spelling of a name.
    pub(crate) oper_blocks: RwLock<HashMap<String, crate::oper::OperBlock>>,
    /// Signalled by `DIE` to request a graceful process shutdown.
    shutdown: Notify,
    /// Optional connection password (`PASS`), swappable by `REHASH`.
    client_password: RwLock<Option<String>>,
    /// `draft/read-marker` state: `owner\0folded_target` → last-read time in
    /// epoch milliseconds. Owners are accounts when logged in (so markers sync
    /// across a user's connections), otherwise folded nicks.
    read_markers: DashMap<String, HashMap<String, u64>>,
    /// Trusted WEBIRC gateways (swappable by `REHASH`). Empty disables `WEBIRC`.
    webirc: RwLock<Vec<crate::config::WebircConfig>>,
    /// Configured S2S link definitions (refreshed by `REHASH`), so operator
    /// `CONNECT` can look up a peer by name at runtime.
    link_configs: RwLock<Vec<crate::config::LinkConfig>>,
    /// TLS client config for operator-initiated outbound links (`CONNECT`).
    /// Reloaded during REHASH when links are configured; None when no links exist.
    link_client_config: RwLock<Option<Arc<rustls::ClientConfig>>>,
    /// Peer names taken down by operator `SQUIT`. The config-driven reconnect
    /// loop stops for these instead of re-dialing; `CONNECT` clears the mark.
    links_admin_down: Mutex<std::collections::HashSet<String>>,
}

/// What tells other servers that a user is the bot of a plugin. Only between
/// servers: no client can set it, or sees it.
const OF_SERVER_UMODE: char = 'S';

/// For how many users modes are kept that came before them, and how much for
/// each: see [`Server::keep_early_umodes`]. Far more than there are bots of
/// plugins in a network, as nobody tells us again what is left out. (It takes
/// less than the users themselves, of whom a peer can introduce any number.)
pub(crate) const MAX_EARLY_UMODES: usize = 65_536;
const MAX_EARLY_UMODE_BYTES: usize = 64;

/// The umodes other servers know of a user, or `None` when none is set (so a
/// burst does not carry a pointless frame per plain user).
fn umode_flags(modes: &[(bool, char)]) -> Option<String> {
    let set = modes.iter().filter(|(on, _)| *on);
    let flags: String = set.map(|(_, letter)| letter).collect();
    (!flags.is_empty()).then(|| format!("+{flags}"))
}

/// A departed identity retained for `WHOWAS` (bounded ring buffer).
#[derive(Debug, Clone)]
pub struct WhowasEntry {
    /// Nickname at departure.
    pub nick: String,
    /// Username / ident.
    pub user: String,
    /// Displayed host (cloaked form).
    pub host: String,
    /// Real name / GECOS.
    pub realname: String,
    /// When the nick was given up (Unix seconds).
    pub departed_at: u64,
}

/// Maximum retained `WHOWAS` entries (across all nicks).
const WHOWAS_CAPACITY: usize = 1024;

impl Server {
    /// Create an empty server with the given identity.
    #[must_use]
    pub fn new(info: ServerInfo) -> Arc<Self> {
        let accounts = AccountStore::new(info.casemapping);
        let opers = AccountStore::new(info.casemapping);
        let history = History::new(info.history_len, info.history_max_targets);
        // msgids are `<sid>-<counter>`: unique network-wide, so cross-server
        // msgid references (replies, reactions, REDACT) stay unambiguous.
        history.set_msgid_prefix(&info.sid);
        let motd = RwLock::new(info.motd.clone());
        Arc::new_cyclic(|weak| Self {
            self_ref: weak.clone(),
            info,
            accounts,
            config_accounts: RwLock::default(),
            opers,
            history,
            metrics: Metrics::default(),
            motd,
            config_path: Mutex::new(None),
            clients: DashMap::new(),
            by_id: DashMap::new(),
            channels: DashMap::new(),
            ip_conns: DashMap::new(),
            monitors: DashMap::new(),
            bans: Mutex::new(Vec::new()),
            tls_config: RwLock::new(None),
            tls_changed: tokio::sync::Notify::new(),
            tls_reload: Mutex::new(()),
            search: OnceLock::new(),
            registration: crate::verify::Registration::default(),
            dnsbl: crate::dnsbl::Dnsbl::default(),
            host_names: crate::rdns::HostNames::default(),
            proxies: crate::proxy::Proxies::default(),
            bots: crate::bot::Bots::default(),
            bot_lists: crate::botlist::BotLists::default(),
            multiclient: RwLock::new(crate::config::MulticlientConfig::default()),
            calls: crate::calls::Calls::default(),
            keys: crate::e2ee::KeyDirectory::default(),
            mailbox: crate::mailbox::Mailbox::default(),
            webpush: crate::webpush::WebPush::default(),
            previews: crate::preview::Previews::default(),
            updates: crate::update::Updates::default(),
            reporting: crate::reporting::Reporting::default(),
            passkeys: crate::passkey::Passkeys::default(),
            external: crate::external::ExternalAuth::default(),
            web_tokens: crate::passkey::WebTokens::default(),
            auth_throttle: crate::authlimit::AuthThrottle::default(),
            web_auth_throttle: crate::authlimit::AuthThrottle::default(),
            filehost: std::sync::OnceLock::new(),
            overrides: RwLock::new(crate::overrides::Overrides::default()),
            overrides_path: RwLock::new(None),
            toggle_base: RwLock::new(crate::overrides::Base::default()),
            registration_open: AtomicBool::new(true),
            user_peaks: Default::default(),
            account_channels: DashMap::new(),
            nicks: crate::nickhold::NickGuard::default(),
            services: crate::service::ServiceRegistry::default(),
            restart: AtomicBool::new(false),
            draining: AtomicBool::new(false),
            drain_phase: std::sync::atomic::AtomicU8::new(DRAIN_SERVING),
            drain_failed_base: AtomicU64::new(0),
            drain_changed: tokio::sync::Notify::new(),
            persistence_path: OnceLock::new(),
            links: DashMap::new(),
            relay_order: parking_lot::Mutex::new(()),
            reaped: parking_lot::Mutex::default(),
            commits_waiting: AtomicUsize::new(0),
            #[cfg(test)]
            relay_waits: AtomicUsize::new(0),
            #[cfg(test)]
            open_hook: SendHook::default(),
            #[cfg(test)]
            race_hook: SendHook::default(),
            remote_routes: DashMap::new(),
            net_joins: DashMap::new(),
            remote_servers: DashMap::new(),
            open: AtomicUsize::new(0),
            closing: tokio::sync::watch::Sender::new(None),
            nick_change_limit: RwLock::new((5, 20)),
            admin_info: RwLock::default(),
            remote_users: DashMap::new(),
            remote_batches: Mutex::new(HashMap::new()),
            relayed_lines: Mutex::new(RelayedLines::default()),
            renamed_channels: Mutex::new(RenamedChannels::default()),
            history_order: (0..HISTORY_ORDER_STRIPES).map(|_| Mutex::new(())).collect(),
            remote_by_uid: DashMap::new(),
            remote_epochs: DashMap::new(),
            remote_channels: DashMap::new(),
            registered_channels: DashMap::new(),
            registration_ids: DashMap::new(),
            last_registration: AtomicU64::new(0),
            chanreg: OnceLock::new(),
            account_io: parking_lot::Mutex::new(()),
            key_mail_io: parking_lot::Mutex::new(()),
            pending_account_deletes: DashMap::new(),
            history_move: RwLock::new(()),
            plugins: OnceLock::new(),
            tls: OnceLock::new(),
            next_id: AtomicU64::new(1),
            boot_id: boot_id(),
            started_at: now_unix(),
            whowas: Mutex::new(VecDeque::new()),
            oper_blocks: RwLock::new(HashMap::new()),
            shutdown: Notify::new(),
            client_password: RwLock::new(None),
            read_markers: DashMap::new(),
            webirc: RwLock::new(Vec::new()),
            link_configs: RwLock::new(Vec::new()),
            link_client_config: RwLock::new(None),
            links_admin_down: Mutex::new(std::collections::HashSet::new()),
        })
    }

    /// Authorise a `WEBIRC` command: the connecting `source_ip` must match one of
    /// the configured gateway's `hosts` globs AND the `password` must match that
    /// gateway (constant-time). Returns `true` only when both hold. No gateways
    /// configured means the `WEBIRC` command is disabled and this is always
    /// `false`.
    #[must_use]
    pub fn webirc_authorize(&self, source_ip: &str, gateway: &str, password: &str) -> bool {
        let mut ok = false;
        for gw in self.webirc.read().iter() {
            // Gate on the source address first, then compare the secret. The
            // password compare runs in constant time; we deliberately test every
            // matching gateway (no early return) so timing does not reveal which
            // gateway name or which host entry matched.
            let host_ok = gw.name == gateway
                && gw
                    .hosts
                    .iter()
                    .any(|h| crate::mask::matches_ip(h, source_ip));
            let pass_ok = crate::s2s::tokens_match(&gw.password, password);
            ok |= host_ok & pass_ok;
        }
        ok
    }

    /// Attach the message-search index.
    pub fn attach_search(&self, index: Arc<crate::search::SearchIndex>) {
        let _ = self.search.set(index);
    }

    /// The message-search index, when search is enabled.
    #[must_use]
    pub fn search_index(&self) -> Option<&Arc<crate::search::SearchIndex>> {
        self.search.get()
    }

    /// Whether this server offers `cap` (some depend on configuration).
    #[must_use]
    pub fn cap_available(&self, cap: crate::cap::Cap) -> bool {
        match cap {
            crate::cap::Cap::Search => self.search.get().is_some(),
            crate::cap::Cap::Calls => self.calls.config().enabled,
            crate::cap::Cap::E2ee => self.keys.config().offered(),
            crate::cap::Cap::WebPush => self.webpush.available(),
            _ => true,
        }
    }

    /// The `[multiclient]` policy.
    #[must_use]
    pub fn multiclient_policy(&self) -> crate::config::MulticlientConfig {
        self.multiclient.read().clone()
    }

    /// The user logged in to the account `folded`, here or on a linked server.
    #[must_use]
    pub fn user_of_account(&self, folded: &str) -> (Option<Arc<ClientEntry>>, Option<RemoteUser>) {
        let local = self
            .clients
            .iter()
            .find(|entry| self.is_user_of(entry, folded))
            .map(|entry| entry.clone());
        let remote = local.is_none().then(|| {
            self.remote_users
                .iter()
                .find(|user| {
                    user.account
                        .as_deref()
                        .is_some_and(|a| self.fold(a) == folded)
                })
                .map(|user| user.clone())
        });
        (local, remote.flatten())
    }

    /// Everyone on this server who is logged in to the account `folded`:
    /// several users if they have different nicks.
    fn local_users_of_account(&self, folded: &str) -> Vec<Arc<ClientEntry>> {
        self.clients
            .iter()
            .filter(|entry| self.is_user_of(entry, folded))
            .map(|entry| entry.clone())
            .collect()
    }

    fn is_user_of(&self, entry: &ClientEntry, folded: &str) -> bool {
        if entry.was_killed() || entry.torn_down.load(Ordering::SeqCst) {
            return false;
        }
        let d = entry.data.lock();
        d.registered && !d.service && d.account.as_deref().is_some_and(|a| self.fold(a) == folded)
    }

    /// Set the `[multiclient]` policy (config apply, tests).
    pub fn set_multiclient_policy(&self, policy: crate::config::MulticlientConfig) {
        *self.multiclient.write() = policy;
    }

    /// The local user the logged-in connection `conn` should attach to
    /// (multiclient), if any: a registered user on this server logged in to
    /// the same account, with room for another connection.
    #[must_use]
    pub fn multiclient_target(&self, conn: &ClientEntry) -> Option<Arc<ClientEntry>> {
        let policy = self.multiclient.read().clone();
        if !policy.enabled {
            return None;
        }
        let login = conn.data.lock().login()?;
        self.clients.iter().find_map(|entry| {
            if entry.id == conn.id || entry.has_ended() {
                return None;
            }
            let d = entry.data.lock();
            let same = d.registered && !d.service && self.same_account(&d, &login);
            drop(d);
            (same && entry.live_connections() < policy.max_connections).then(|| entry.clone())
        })
    }

    /// Whether `user` is logged in to the very account that `login` was to,
    /// not to another one that had or has its name, and both logins count.
    fn same_account(&self, user: &ClientData, login: &Login) -> bool {
        user.login().is_some_and(|theirs| {
            theirs.key == login.key
                && self.fold(&theirs.account) == self.fold(&login.account)
                && !self.login_ended(&theirs)
                && !self.login_ended(login)
        })
    }

    /// Whether the account that `login` was to is there no more.
    pub(crate) fn login_ended(&self, login: &Login) -> bool {
        self.config_login_ended(&login.account, login.key, login.began)
            || self.registered_login_ended(&login.account, login.key)
    }

    /// Attach `conn` to `user` ([`Self::multiclient_target`] chose them), if
    /// they are still logged in to the account that `conn` is: one step, so
    /// that `conn` gets nothing that is for somebody else.
    pub(crate) fn attach_device(&self, user: &ClientEntry, conn: &Arc<ClientEntry>) -> bool {
        let Some(login) = conn.data.lock().login() else {
            return false;
        };
        let data = user.data.lock();
        let same = self.same_account(&data, &login);
        if same {
            user.attach(conn.clone());
        }
        same
    }

    /// Forget a connection entry's own nick claim and id index (it became an
    /// attached connection of another user).
    pub fn forget_connection_identity(&self, conn: &ClientEntry) {
        let nick = conn.nick();
        if nick != "*" && !nick.is_empty() {
            let folded = self.fold(&nick);
            if self.clients.get(&folded).is_some_and(|e| e.id == conn.id) {
                self.release_nick(&folded);
            }
        }
        self.by_id.remove(&conn.id);
    }

    /// Whether a user whose own connection just closed stays on the server
    /// (multiclient): it has other connections, or is always-on.
    #[must_use]
    pub fn user_outlives_connection(&self, user: &ClientEntry) -> bool {
        let policy = self.multiclient.read().clone();
        if !policy.enabled || user.was_killed() {
            return false;
        }
        let d = user.data.lock();
        if !d.registered || d.account.is_none() || d.service {
            return false;
        }
        // Nobody could come back to such a session: that takes a login here.
        let services = d.services_account;
        drop(d);
        user.live_connections() > 1 || (policy.always_on && !services)
    }

    /// A connection of `user` closed and `remaining` are left: with none
    /// left, an always-on user goes away (auto-away) and waits; anyone else
    /// quits.
    pub fn after_connection_left(&self, user: &Arc<ClientEntry>, remaining: usize, reason: &str) {
        if remaining > 0 {
            return;
        }
        let policy = self.multiclient.read().clone();
        let has_account = {
            let d = user.data.lock();
            d.account.is_some() && !d.services_account
        };
        // (With a logout on its way, the account is as good as gone.)
        if policy.always_on && has_account && !user.was_killed() && !user.logout_pending() {
            #[cfg(test)]
            self.race_hook.call_outer("detach");
            user.mark_detached();
            // Whoever ended it before this left that to its connection, which
            // is this one; from here on they see that there is none.
            if user.logout_pending() || user.was_killed() {
                self.teardown_user(user, reason);
                return;
            }
            if user.data.lock().away.is_none() {
                self.set_away(user, Some(&policy.auto_away_message));
                user.auto_away.store(true, Ordering::SeqCst);
            }
            tracing::info!(event = "multiclient.detached", nick = %user.nick(), "always-on user has no connections");
        } else {
            self.teardown_user(user, reason);
        }
    }

    /// Remove a user from the server for good — QUIT to its channels, S2S
    /// withdrawal, nick release — exactly once, however many of its
    /// connections report the end.
    pub fn teardown_user(&self, user: &Arc<ClientEntry>, reason: &str) {
        if user.torn_down.swap(true, Ordering::SeqCst) {
            // It was torn down from outside (see `kill_local`). A command its
            // connection was running then may have joined a channel or taken
            // a nick since.
            if self.left_behind(user) {
                self.withdraw_local(user.id, reason);
                self.disconnect(user, reason);
            }
            return;
        }
        self.calls.forget_client(user.id);
        self.keys.forget_client(user.id);
        self.mailbox.forget_client(user.id);
        if self.multiclient.read().rejoin {
            let (account, key, channels) = {
                let d = user.data.lock();
                (
                    d.account.clone().filter(|_| !d.services_account),
                    d.account_key.unwrap_or_default(),
                    d.channels.clone(),
                )
            };
            if let Some(account) = account {
                let names: Vec<String> = channels
                    .iter()
                    .filter_map(|f| self.find_channel(f).map(|c| c.data.lock().name.clone()))
                    .collect();
                self.remember_account_channels(&account, key, names);
            }
        }
        if user.data.lock().registered {
            self.snotice(
                crate::oper::Watch::Connect,
                &format!("{} disconnected: {reason}", user.real_hostmask()),
            );
            self.withdraw_local(user.id, reason);
        }
        self.disconnect(user, reason);
    }

    /// Whether a user who was torn down is in a channel or holds a nick.
    fn left_behind(&self, user: &ClientEntry) -> bool {
        let (nick, in_channel) = {
            let d = user.data.lock();
            (self.fold(&d.nick), !d.channels.is_empty())
        };
        in_channel || self.clients.get(&nick).is_some_and(|c| c.id == user.id)
    }

    /// End always-on sessions that have had no connection for longer than the
    /// configured expiry (housekeeping).
    pub fn expire_always_on(&self) -> usize {
        let expiry = self.multiclient.read().always_on_expiry_secs;
        let now = now_unix();
        let stale: Vec<Arc<ClientEntry>> = self
            .by_id
            .iter()
            .filter(|e| {
                e.live_connections() == 0
                    && e.detached_since()
                        .is_some_and(|t| now.saturating_sub(t) >= expiry)
            })
            .map(|e| e.clone())
            .collect();
        for user in &stale {
            self.teardown_user(user, "Always-on session expired");
        }
        stale.len()
    }

    /// Set or clear a user's away state on the server's initiative
    /// (multiclient auto-away), telling `away-notify` co-members and peers.
    pub fn set_away(&self, user: &Arc<ClientEntry>, message: Option<&str>) {
        let (nick, uname, host, channels) = {
            let mut d = user.data.lock();
            d.away = message.map(str::to_owned);
            (
                d.nick.clone(),
                d.user.clone(),
                d.host.clone(),
                d.channels.clone(),
            )
        };
        let mut line = Line::user(&nick, &uname, &host).command("AWAY");
        if let Some(msg) = message {
            line = line.trailing(msg);
        }
        let event =
            crate::deliver::Event::new(line.body()).with_time(format_server_time(now_millis()));
        let mut seen: HashSet<u64> = HashSet::from([user.id]);
        for folded in &channels {
            if let Some(channel) = self.find_channel(folded) {
                for (member, _) in channel.member_snapshot() {
                    if seen.insert(member.id) && member.caps().has(crate::cap::Cap::AwayNotify) {
                        crate::deliver::to_client(&member, &event);
                    }
                }
            }
        }
        self.propagate_away(user.id, message);
    }

    /// The capabilities currently offered.
    #[must_use]
    pub fn offered_caps(&self) -> Vec<crate::cap::Cap> {
        crate::cap::Cap::ALL
            .iter()
            .copied()
            .filter(|c| self.cap_available(*c))
            .collect()
    }

    /// Tell `cap-notify` connections which capabilities appeared or went
    /// away since `before` (`CAP NEW` / `CAP DEL`); a removed capability is
    /// also switched off on every connection that had it.
    pub fn announce_cap_changes(&self, before: &[crate::cap::Cap]) {
        let after = self.offered_caps();
        let push = crate::cap::Cap::WebPush;
        if before.contains(&push) != after.contains(&push) {
            self.announce_vapid(after.contains(&push));
        }
        let (new, del) =
            crate::cap::availability_change(before, &after, self.registration.cap_policy());
        if new.is_none() && del.is_none() {
            return;
        }
        let removed: Vec<crate::cap::Cap> = before
            .iter()
            .copied()
            .filter(|c| !after.contains(c))
            .collect();
        for user in self.clients_snapshot() {
            for conn in user.connections() {
                let mut caps = conn.own_caps();
                for cap in &removed {
                    caps.remove(*cap);
                }
                conn.set_caps(caps);
            }
            user.recompute_caps();
        }
        self.send_cap_changes(new.as_deref(), del.as_deref());
    }

    /// The SASL mechanisms on offer right now: the `sasl` capability's value.
    #[must_use]
    pub fn sasl_mechanisms(&self) -> String {
        let mut mechs = crate::cap::SASL_MECHANISMS.to_vec();
        if self.passkeys.rp().is_some() {
            mechs.push(crate::cap::SASL_PASSKEY);
        }
        if self.external.providers().oauth.is_some() {
            mechs.push(crate::cap::SASL_BEARER);
        }
        mechs.join(",")
    }

    /// `CAP NEW` and `CAP DEL` with these lists, to all who want to know.
    fn send_cap_changes(&self, new: Option<&str>, del: Option<&str>) {
        for user in self.clients_snapshot() {
            for conn in user.connections() {
                if !conn.cap_notify.load(Ordering::Relaxed)
                    && !conn.own_caps().has(crate::cap::Cap::CapNotify)
                {
                    continue;
                }
                let nick = conn.nick();
                let nick = if nick.is_empty() {
                    "*".to_owned()
                } else {
                    nick
                };
                for (sub, list) in [("NEW", new), ("DEL", del)] {
                    if let Some(list) = list {
                        conn.send_direct(
                            Line::server(&self.info.name)
                                .command("CAP")
                                .param(&nick)
                                .param(sub)
                                .trailing(list)
                                .build(),
                        );
                    }
                }
            }
        }
    }

    /// Tell registered connections that `ISUPPORT VAPID` appeared (with
    /// the key) or went away, as Web Push is switched on or off live.
    fn announce_vapid(&self, on: bool) {
        match (on, self.webpush.vapid()) {
            (true, Some(vapid)) => {
                self.announce_isupport(&format!("VAPID={}", vapid.public_key()));
            }
            (true, None) => {}
            (false, _) => self.announce_isupport("-VAPID"),
        }
    }

    /// Tell registered connections that one `ISUPPORT` token appeared or
    /// changed, or (with a `-` in front) went away.
    pub(crate) fn announce_isupport(&self, token: &str) {
        for user in self.clients_snapshot() {
            for conn in user.connections() {
                // A connection still registering gets the current state
                // in its welcome burst; a 005 before 001 would confuse it.
                if !conn.nick().is_empty() && conn.data.lock().registered {
                    self.send_isupport_token(&conn, token);
                }
            }
        }
    }

    /// Send one `ISUPPORT` token to `conn` (see [`Self::announce_isupport`]).
    pub(crate) fn send_isupport_token(&self, conn: &ClientEntry, token: &str) {
        let line = Line::server(&self.info.name)
            .command("005")
            .param(&conn.nick())
            .param(token)
            .trailing("are supported by this server")
            .build();
        // draft/extended-isupport: with `batch` too, a 005 travels
        // only in a `draft/isupport` batch (as from `ISUPPORT`).
        let caps = conn.own_caps();
        if !(caps.has(crate::cap::Cap::Batch) && caps.has(crate::cap::Cap::ExtendedIsupport)) {
            conn.send_direct(line);
            return;
        }
        let reference = self.history.next_msgid();
        conn.send_direct(
            Line::server(&self.info.name)
                .command("BATCH")
                .param(&format!("+{reference}"))
                .param("draft/isupport")
                .build(),
        );
        conn.send_direct(crate::session::prepend_tag(
            &line,
            &format!("batch={reference}"),
        ));
        conn.send_direct(
            Line::server(&self.info.name)
                .command("BATCH")
                .param(&format!("-{reference}"))
                .build(),
        );
    }

    /// Re-apply the switchable settings: override, else config value.
    fn apply_toggles(&self) {
        let base = *self.toggle_base.read();
        let ov = self.overrides.read().clone();
        let mut calls = self.calls.config();
        calls.enabled = ov.calls.unwrap_or(base.calls);
        self.calls.set_config(calls);
        let mut keys = self.keys.config();
        keys.enabled = ov.e2ee.unwrap_or(base.e2ee);
        self.keys.set_config(keys);
        self.multiclient.write().enabled = ov.multiclient.unwrap_or(base.multiclient);
        self.registration_open.store(
            ov.registration.unwrap_or(base.registration),
            Ordering::Relaxed,
        );
    }

    /// Whether self-registration is open (the `registration` setting).
    #[must_use]
    pub fn registration_open(&self) -> bool {
        self.registration_open.load(Ordering::Relaxed)
    }

    /// Load persisted overrides from `path` and keep saving there.
    ///
    /// # Errors
    ///
    /// Returns a message for an unreadable or malformed file.
    pub fn load_overrides(&self, path: PathBuf) -> Result<(), String> {
        *self.overrides.write() = crate::overrides::Overrides::load(&path)?;
        *self.overrides_path.write() = Some(path);
        self.apply_toggles();
        Ok(())
    }

    /// The switchable settings with their effective values.
    #[must_use]
    pub fn settings(&self) -> serde_json::Value {
        let base = *self.toggle_base.read();
        let ov = self.overrides.read().clone();
        serde_json::Value::Array(
            crate::overrides::SETTINGS
                .iter()
                .map(|(key, description)| {
                    let default = base.get(key).unwrap_or(false);
                    let overridden = ov.get(key);
                    serde_json::json!({
                        "key": key,
                        "description": description,
                        "value": overridden.unwrap_or(default),
                        "default": default,
                        "overridden": overridden.is_some(),
                    })
                })
                .collect(),
        )
    }

    /// Change a switchable setting (`on`, `off` or `default`), apply it and
    /// persist the overrides.
    ///
    /// # Errors
    ///
    /// Returns a message for an unknown key or value, or a failed save.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<serde_json::Value, String> {
        let parsed = crate::overrides::parse_value(value)
            .ok_or_else(|| format!("invalid value {value:?}; use on, off or default"))?;
        let before = self.offered_caps();
        {
            let mut ov = self.overrides.write();
            let slot = ov
                .slot(key)
                .ok_or_else(|| format!("unknown setting {key:?}"))?;
            *slot = parsed;
        }
        self.apply_toggles();
        self.announce_cap_changes(&before);
        self.sync_all_commands();
        if let Some(path) = self.overrides_path.read().clone() {
            // The change is already live; say so rather than suggest it failed.
            self.overrides
                .read()
                .save(&path)
                .map_err(|e| format!("{key} is now {value}, but not persisted: {e}"))?;
        }
        tracing::info!(event = "settings.changed", %key, %value, "runtime setting changed");
        Ok(self.settings())
    }

    /// Persist and announce a key-directory change (`None` = removed).
    pub fn sync_device(
        &self,
        account: &str,
        device: &str,
        record: Option<&crate::e2ee::DeviceRecord>,
        updated_ms: u64,
    ) {
        let json = record.and_then(|r| serde_json::to_string(r).ok());
        if let Some(store) = self.chanreg.get() {
            store.save_device(account, device, json.as_deref(), updated_ms);
        }
        self.forget_evicted_devices();
        if !self.links.is_empty() {
            let msg = crate::s2s::LinkMessage::KeySync {
                account: account.to_owned(),
                device: device.to_owned(),
                updated_ms,
                record: record
                    .and_then(crate::e2ee::DeviceRecord::synced_json)
                    .unwrap_or_else(|| "*".to_owned()),
            };
            self.propagate_to_links(&msg.to_line());
        }
        if record.is_none() {
            self.forget_device_mail(account, device);
        }
        self.announce_device_changes();
    }

    /// Store a device whose keys changed only on this server: a one-time key
    /// that no peer has was handed out or added.
    pub fn save_device(&self, account: &str, device: &str, record: &crate::e2ee::DeviceRecord) {
        if let Some(store) = self.chanreg.get()
            && let Ok(json) = serde_json::to_string(record)
        {
            store.save_device(account, device, Some(&json), record.updated_ms);
        }
    }

    /// Tell those who asked for an account's devices that they changed:
    /// `KEYS CHANGED <account>`.
    fn announce_device_changes(&self) {
        let changed: HashSet<String> = self.keys.take_changed().into_iter().collect();
        for account in changed {
            let watchers = self.keys.watchers(&account);
            self.tell_key_users(&watchers, "CHANGED", &account);
        }
    }

    /// Send `KEYS <verb> <param>` to every connection of `users` that
    /// negotiated `ferrix.chat/e2ee`.
    fn tell_key_users(&self, users: &[u64], verb: &str, param: &str) {
        let line = Line::server(&self.info.name)
            .command("KEYS")
            .param(verb)
            .param(param)
            .build();
        for id in users {
            let user = self.by_id.get(id).map(|e| e.value().clone());
            if let Some(user) = user {
                user.for_each_connection(|conn| {
                    if conn.own_caps().has(crate::cap::Cap::E2ee) {
                        conn.send_direct(line.clone());
                    }
                });
            }
        }
    }

    /// Keep an encryption handshake for `recipients` and pass it on to the
    /// other servers. Returns its id and the number of devices it waits for.
    pub fn send_key_mail(
        &self,
        sender: &str,
        content: &str,
        recipients: Vec<crate::mailbox::Device>,
    ) -> (String, usize) {
        let mail = crate::mailbox::Mail {
            id: format!("{}{}", boot_id(), boot_id()),
            time_ms: now_millis(),
            sender: sender.to_owned(),
            content: content.into(),
        };
        let id = mail.id.clone();
        let lines = key_mail_lines(&mail, &recipients);
        // Stored first: a link that comes up now gets it with the burst.
        let io = self.key_mail_io.lock();
        let stored = self.mailbox.store(mail, recipients);
        self.save_key_mail(&id, &stored);
        drop(io);
        if !self.links.is_empty() {
            for line in &lines {
                self.propagate_to_links(line);
            }
        }
        self.announce_key_mail(&stored);
        (id, stored.recipients.len())
    }

    /// Write a new mailbox entry to the database. The caller holds
    /// `key_mail_io` since it stored the entry.
    fn save_key_mail(&self, id: &str, stored: &crate::mailbox::Stored) {
        if let Some(store) = self.chanreg.get() {
            for (dropped, device) in &stored.dropped {
                store.delete_key_mail(dropped, device.as_ref());
            }
            if let Some((mail, waiting)) = self.mailbox.get(id) {
                store.save_key_mail(&mail, &waiting);
            }
        }
    }

    /// Tell the recipients of a new mailbox entry.
    fn announce_key_mail(&self, stored: &crate::mailbox::Stored) {
        for device in &stored.recipients {
            let listeners = self.mailbox.listeners(device);
            // A user that logged in to another account since is not told.
            let listeners: Vec<u64> = listeners
                .into_iter()
                .filter(|id| self.user_has_account(*id, &device.0))
                .collect();
            self.tell_key_users(&listeners, "WAITING", &device.1);
        }
    }

    fn user_has_account(&self, id: u64, folded: &str) -> bool {
        self.by_id.get(&id).is_some_and(|user| {
            let account = user.data.lock().account.clone();
            account.is_some_and(|a| self.fold(&a) == folded)
        })
    }

    /// `device` has fetched these mailbox entries.
    pub fn acknowledge_key_mail(&self, device: &crate::mailbox::Device, ids: &[&str]) -> usize {
        let io = self.key_mail_io.lock();
        let done = self.mailbox.acknowledge(device, ids);
        if let Some(store) = self.chanreg.get() {
            for id in &done {
                store.delete_key_mail(id, Some(device));
            }
        }
        drop(io);
        if !done.is_empty() && !self.links.is_empty() {
            self.propagate_to_links(&key_ack_line(device, &done));
        }
        done.len()
    }

    /// Keep an encrypted message of `message.account` for the account
    /// `message.target`, to which nobody was logged in when it was sent, and
    /// wake that account's devices. Under the [`Self::history_order`] of
    /// [`Self::kept_key`].
    fn keep_sealed(&self, mut message: crate::history::StoredMessage, sealed: &str) {
        let Some(account) = message.account.clone() else {
            return;
        };
        let folded = self.fold(&message.target);
        let silences =
            |user: &ClientEntry, source: &str| user.silences(source, self.info.casemapping);
        // (Users of one account share its history: it is withheld only if
        // all of them ignore the sender.)
        let users = self.local_users_of_account(&folded);
        message.withheld_from = users
            .first()
            .filter(|_| users.iter().all(|user| silences(user, &message.source)))
            .map(|user| self.client_dm_identity(user));
        let message = Arc::new(message);
        self.history
            .record(&self.kept_key(&account, &folded), message.clone());
        let event_to = |to: &str| {
            crate::deliver::Event::new(format!(
                ":{} {} {to} :{}",
                message.source,
                message.kind.command(),
                crate::e2ee::FALLBACK_TEXT
            ))
            .with_time(format_server_time(message.time_ms))
            .with_account(Some(account.clone()))
            .with_bot(message.bot)
            .with_msgid(message.msgid.clone())
            .with_client_tags(format!("{}={sealed}", crate::e2ee::MESSAGE_TAG))
        };
        // Whoever has logged in since gets it now. (Looked up once it is
        // stored: who comes later finds it in the history.)
        for user in self.local_users_of_account(&folded) {
            if !silences(&user, &message.source) {
                crate::deliver::to_client(&user, &event_to(&user.nick()));
            }
        }
        if message.kind == crate::history::MessageKind::PrivMsg && message.withheld_from.is_none() {
            let mut caps = crate::cap::CapSet::empty();
            for cap in [
                crate::cap::Cap::MessageTags,
                crate::cap::Cap::ServerTime,
                crate::cap::Cap::AccountTag,
            ] {
                caps.insert(cap);
            }
            self.push_to_account(
                &message.target,
                caps,
                &event_to(&message.target),
                Some(&account),
            );
        }
    }

    /// The history of the direct messages between two accounts.
    fn kept_key(&self, a: &str, b: &str) -> String {
        let party = |account: &str| format!("a:{}", self.fold(account));
        crate::history::pair_key(&party(a), &party(b))
    }

    /// [`Self::keep_sealed`] here and on every other server. A redaction
    /// comes before all of it or after.
    pub fn keep_sealed_everywhere(
        &self,
        message: crate::history::StoredMessage,
        sealed: &str,
        line: &bytes::Bytes,
    ) {
        let account = message.account.as_deref().unwrap_or_default();
        let _order = self.history_order(&self.kept_key(account, &message.target));
        self.propagate_to_links(line);
        self.keep_sealed(message, sealed);
    }

    /// A peer's `SKEPT` (`line`), kept and passed on, unless it is here
    /// already or no ciphertext. A redaction comes before that or after.
    /// Returns whether it was passed on.
    pub fn keep_remote_sealed(
        &self,
        peer_sid: &str,
        message: crate::history::StoredMessage,
        sealed: &str,
        line: &bytes::Bytes,
    ) -> bool {
        let Some(account) = message.account.as_deref() else {
            return false;
        };
        let key = self.kept_key(account, &message.target);
        let _order = self.history_order(&key);
        if !crate::e2ee::valid_message(sealed) || self.history.find(&key, &message.msgid).is_some()
        {
            return false;
        }
        // (An account this server does not know has no history here.)
        if self.accounts.exists(&message.target) {
            self.keep_sealed(message, sealed);
        }
        self.forward_to_links(peer_sid, line);
        true
    }

    /// A peer's `SKACK`. Returns whether it changed anything here.
    pub fn apply_remote_key_ack(&self, device: &str, ids: &str) -> bool {
        let Some(device) = crate::mailbox::parse_device(device) else {
            return false;
        };
        let ids: Vec<&str> = ids.split(' ').collect();
        let _io = self.key_mail_io.lock();
        let done = self.mailbox.acknowledge(&device, &ids);
        if let Some(store) = self.chanreg.get() {
            for id in &done {
                store.delete_key_mail(id, Some(&device));
            }
        }
        !done.is_empty()
    }

    /// A peer's `SKMAIL`: an entry begins to arrive.
    pub fn begin_remote_key_mail(
        &self,
        peer_sid: &str,
        id: &str,
        time_ms: u64,
        sender: &str,
        recipients: &str,
    ) {
        let recipients: Vec<_> = recipients
            .split(' ')
            .filter_map(crate::mailbox::parse_device)
            .collect();
        let now = now_millis();
        // The peer does not know yet that some have it (they were connected
        // here while the servers were apart).
        for device in &recipients {
            if self.mailbox.settled(id, device) {
                self.send_to_link(peer_sid, key_ack_line(device, &[id.to_owned()]));
            }
        }
        let mail = crate::mailbox::Mail {
            id: id.to_owned(),
            time_ms: time_ms.min(now),
            sender: sender.to_owned(),
            content: "".into(),
        };
        self.mailbox.begin(peer_sid, mail, recipients, now);
    }

    /// A peer's `SKDATA`: a piece of an arriving entry. A complete one is
    /// stored, then passed on: never in part, or a link that comes up in the
    /// middle would miss its start.
    pub fn remote_key_mail_piece(&self, peer_sid: &str, id: &str, last: bool, piece: &str) {
        let io = self.key_mail_io.lock();
        let Some(stored) = self.mailbox.piece(peer_sid, id, piece, last) else {
            return;
        };
        self.save_key_mail(id, &stored);
        drop(io);
        if let Some((mail, waiting)) = self.mailbox.get(id) {
            for line in key_mail_lines(&mail, &waiting) {
                self.forward_to_links(peer_sid, &line);
            }
        }
        self.announce_key_mail(&stored);
    }

    /// Delete the mail of a removed device. The other servers do the same
    /// when they hear of the removal.
    fn forget_device_mail(&self, account: &str, device: &str) {
        let device = (account.to_owned(), device.to_owned());
        let _io = self.key_mail_io.lock();
        let ids = self.mailbox.forget_device(&device);
        if let Some(store) = self.chanreg.get() {
            for id in ids {
                store.delete_key_mail(&id, Some(&device));
            }
        }
    }

    /// Delete mailbox entries nobody fetched in time (housekeeping).
    pub fn expire_key_mail(&self) {
        let _io = self.key_mail_io.lock();
        let old = self.mailbox.expire(now_millis());
        if let Some(store) = self.chanreg.get() {
            for id in old {
                store.delete_key_mail(&id, None);
            }
        }
    }

    /// Delete the stored removal records the key directory no longer keeps.
    fn forget_evicted_devices(&self) {
        for (account, device) in self.keys.take_evicted() {
            if let Some(store) = self.chanreg.get() {
                store.delete_device(&account, &device);
            }
        }
    }

    /// Drop removal records of devices older than
    /// [`crate::e2ee::TOMBSTONE_TTL_MS`].
    pub fn expire_device_tombstones(&self) {
        self.keys.expire_tombstones(now_millis());
        self.forget_evicted_devices();
    }

    /// Load or create the VAPID key once Web Push is enabled (saved with
    /// persistence, so subscriptions stay valid across restarts). With
    /// persistence, Web Push stays off unless the key is durably stored:
    /// a key that a restart would replace invalidates every subscription.
    pub fn ensure_vapid(&self) {
        if !self.webpush.config().enabled || self.webpush.vapid().is_some() {
            return;
        }
        let store = self.chanreg.get();
        let stored = match store.map(ChanRegStore::load_vapid).transpose() {
            Ok(stored) => stored.flatten(),
            Err(err) => {
                tracing::error!(%err, "webpush: reading the VAPID key failed, Web Push stays off");
                return;
            }
        };
        match crate::webpush::Vapid::load_or_generate(stored.as_deref()) {
            Ok((vapid, generated)) => {
                if let Some(pkcs8) = generated {
                    match store {
                        Some(store) => {
                            if let Err(err) = store.save_vapid(&pkcs8) {
                                tracing::error!(%err, "webpush: storing the VAPID key failed, Web Push stays off");
                                return;
                            }
                        }
                        None => tracing::warn!(
                            "webpush: no persistence; the VAPID key and subscriptions last until restart"
                        ),
                    }
                }
                self.webpush.set_vapid(vapid);
            }
            Err(err) => tracing::error!(%err, "webpush: no VAPID key, Web Push stays off"),
        }
    }

    /// Register (or renew) a push subscription for the account `entry` is
    /// logged in as, persisted before it takes effect. Serialised with
    /// every other subscription change, including account deletion: a
    /// subscription is never stored for an account that is gone.
    ///
    /// # Errors
    ///
    /// Returns why the subscription was refused; nothing changed then.
    pub fn register_push(
        &self,
        entry: &ClientEntry,
        endpoint: &str,
        keys: &str,
    ) -> Result<String, crate::webpush::RegisterError> {
        use crate::webpush::RegisterError;
        let _guard = self.webpush.lock();
        // Checked under the lock: account deletion logs sessions out before
        // it takes the lock to remove the account's subscriptions.
        let (account, login) = {
            let data = entry.data.lock();
            (data.account.clone(), data.account_key.unwrap_or_default())
        };
        let account = account
            .filter(|_| !entry.logout_pending())
            .map(|a| self.fold(&a))
            .ok_or(RegisterError::NoAccount)?;
        // The subscription belongs to the account this session logged in
        // to; a session left over from a replaced account of the same name
        // cannot register for its successor.
        if login != self.account_incarnation(&account) {
            return Err(RegisterError::NoAccount);
        }
        let now = now_millis();
        let mut sub = self.webpush.prepare(&account, endpoint, keys, now)?;
        sub.account_created = login;
        if let Some(store) = self.chanreg.get() {
            let expired_before = now.saturating_sub(crate::webpush::SUBSCRIPTION_TTL_MS);
            if let Err(err) = store.save_push(&account, &sub, expired_before) {
                tracing::warn!(%err, %account, "webpush: storing a push subscription failed");
                return Err(RegisterError::Storage);
            }
        }
        self.webpush.commit(&account, sub);
        Ok(account)
    }

    /// Remove a push subscription of `account` (`WEBPUSH UNREGISTER`).
    ///
    /// # Errors
    ///
    /// Returns the database error; the subscription stays then, so the
    /// client can retry.
    ///
    /// Returns `Ok(false)`, changing nothing, when `entry` is not logged in
    /// to the account of its name that exists now (the same check as
    /// [`Self::register_push`]).
    ///
    /// # Errors
    /// The database deletion failed; nothing changed then.
    pub fn unregister_push(&self, entry: &ClientEntry, endpoint: &str) -> rusqlite::Result<bool> {
        let _guard = self.webpush.lock();
        let (account, login) = {
            let data = entry.data.lock();
            (data.account.clone(), data.account_key.unwrap_or_default())
        };
        let Some(account) = account
            .filter(|_| !entry.logout_pending())
            .map(|a| self.fold(&a))
        else {
            return Ok(false);
        };
        if login != self.account_incarnation(&account) {
            return Ok(false);
        }
        if let Some(store) = self.chanreg.get() {
            store.delete_push(&account, Some(endpoint), None)?;
        }
        self.webpush.remove(&account, endpoint, None);
        Ok(true)
    }

    /// Drop the registration of `endpoint` made at `generation` (expired,
    /// or gone at the push service) unless it was renewed meanwhile.
    fn expire_push(&self, account: &str, endpoint: &str, generation: u64) {
        let _guard = self.webpush.lock();
        if !self.webpush.is_current(account, endpoint, generation) {
            return;
        }
        if let Some(store) = self.chanreg.get()
            && let Err(err) = store.delete_push(account, Some(endpoint), Some(generation))
        {
            tracing::warn!(%err, %account, "webpush: deleting a push subscription failed");
            return;
        }
        self.webpush.remove(account, endpoint, Some(generation));
    }

    /// Which account of this name exists now: the default for an account from
    /// the configuration (or none).
    fn account_incarnation(&self, account: &str) -> crate::account::AccountKey {
        self.accounts
            .info(account)
            .map_or_else(Default::default, |i| i.key)
    }

    /// Push `event` to the subscriptions of `dest`'s account (Web Push):
    /// a direct message, or a channel message that mentions it. Nothing
    /// for a user without an account, or for the account's own messages.
    pub fn push_to(
        &self,
        dest: &ClientEntry,
        event: &crate::deliver::Event,
        sender_account: Option<&str>,
    ) {
        if !self.webpush.available() {
            return;
        }
        let (account, login) = {
            let data = dest.data.lock();
            (data.account.clone(), data.account_key.unwrap_or_default())
        };
        let Some(account) = account else {
            return;
        };
        // A session left over from a replaced account of the same name
        // does not wake its successor's devices; their subscriptions stay.
        if login == self.account_incarnation(&account) {
            self.push_to_account(&account, dest.caps(), event, sender_account);
        }
    }

    /// [`Server::push_to`] for the account itself, logged in or not.
    /// `caps` decide what the pushed line carries.
    pub fn push_to_account(
        &self,
        account: &str,
        caps: crate::cap::CapSet,
        event: &crate::deliver::Event,
        sender_account: Option<&str>,
    ) {
        let folded = self.fold(account);
        if !self.webpush.available()
            || sender_account.is_some_and(|s| self.fold(s) == folded)
            || !self.webpush.has(&folded)
        {
            return;
        }
        let incarnation = self.account_incarnation(account);
        let (mut targets, mut stale) = self.webpush.take_targets(&folded, now_millis());
        // A subscription made for another account of the same name (one
        // deleted since, whose clean-up failed to reach the database) is
        // never used, and removed.
        // While no self-managed account of the name is loaded (an account
        // from the configuration, or the moment a REHASH reloads accounts)
        // such a subscription is only skipped, not removed.
        targets.retain(|sub| {
            let current = sub.account_created == incarnation;
            if !current && incarnation != crate::account::AccountKey::default() {
                stale.push(sub.clone());
            }
            current
        });
        for sub in stale {
            self.expire_push(&folded, &sub.endpoint, sub.updated_ms);
        }
        let (Some(vapid), false) = (self.webpush.vapid(), targets.is_empty()) else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Some(server) = self.self_ref.upgrade() else {
            return;
        };
        let rendered = event.render_for(caps);
        let payload = crate::webpush::fit_payload(&String::from_utf8_lossy(&rendered));
        let subject = self
            .webpush
            .config()
            .subject
            .unwrap_or_else(|| format!("https://{}", self.info.name));
        let permits = self.webpush.inflight();
        for sub in targets {
            // Bounded admission: a push that finds the queue full is
            // dropped rather than piling up behind slow push services.
            let Some(admitted) = self.webpush.admit() else {
                self.metrics.labelled.incr(
                    "webpush_total",
                    "Web Push deliveries by outcome",
                    "outcome",
                    "dropped",
                );
                continue;
            };
            let (server, vapid, subject, payload, permits, folded) = (
                server.clone(),
                vapid.clone(),
                subject.clone(),
                payload.clone(),
                permits.clone(),
                folded.clone(),
            );
            runtime.spawn(async move {
                // Bounded concurrency; a push that cannot get a slot within
                // the timeout of the ones ahead of it waits its turn.
                let _admitted = admitted;
                let Ok(_permit) = permits.acquire_owned().await else {
                    return;
                };
                // Web Push may have been switched off, or the subscription
                // removed, while this push waited for a slot.
                if !server.webpush.available()
                    || !server
                        .webpush
                        .is_current(&folded, &sub.endpoint, sub.updated_ms)
                {
                    return;
                }
                let outcome = crate::webpush::deliver(&vapid, &subject, &sub, &payload).await;
                if outcome == crate::webpush::Outcome::Gone {
                    tracing::info!(event = "webpush.gone", account = %folded, "push subscription expired at the push service");
                    server.expire_push(&folded, &sub.endpoint, sub.updated_ms);
                }
                server.metrics.labelled.incr(
                    "webpush_total",
                    "Web Push deliveries by outcome",
                    "outcome",
                    match outcome {
                        crate::webpush::Outcome::Delivered => "delivered",
                        crate::webpush::Outcome::Gone => "gone",
                        crate::webpush::Outcome::Failed => "failed",
                    },
                );
            });
        }
    }

    /// Push a channel message to the local members it mentions (except the
    /// sender `except`): one push per account, however many of its nicks
    /// are mentioned. Cheap when nobody has a push subscription.
    pub fn push_mentions(
        &self,
        channel: &ChannelEntry,
        event: &crate::deliver::Event,
        text: &str,
        except: Option<u64>,
        sender_account: Option<&str>,
    ) {
        // Whom an encrypted message mentions, only its readers know.
        if event.is_sealed() {
            return;
        }
        if !self.webpush.available() || !self.webpush.any() {
            return;
        }
        // Folded once, with the casemapping nicks are compared by.
        let hay = self.fold(crate::webpush::mention_text(text));
        let members: Vec<u64> = channel.data.lock().members.keys().copied().collect();
        let mut pushed = HashSet::new();
        for id in members {
            if Some(id) == except {
                continue;
            }
            let Some(member) = self.client_by_id(id) else {
                continue;
            };
            // Only members whose account has a subscription are scanned.
            let (account, login) = {
                let data = member.data.lock();
                (data.account.clone(), data.account_key.unwrap_or_default())
            };
            let Some(account) = account else {
                continue;
            };
            let folded = self.fold(&account);
            if pushed.contains(&folded) || !self.webpush.has(&folded) {
                continue;
            }
            // A session left over from a replaced account gets no push
            // (see `push_to`), and must not use up the account's one push
            // for a current session mentioned in the same message.
            if login != self.account_incarnation(&account) {
                continue;
            }
            if crate::webpush::mentions_folded(&hay, &self.fold(&member.nick())) {
                self.push_to(&member, event, sender_account);
                pushed.insert(folded);
            }
        }
    }

    /// Apply a peer's `SKEY`. Returns whether it changed anything.
    pub fn apply_remote_device(
        &self,
        account: &str,
        device: &str,
        updated_ms: u64,
        record: &str,
    ) -> bool {
        let parsed = if record == "*" {
            None
        } else {
            match serde_json::from_str::<crate::e2ee::DeviceRecord>(record) {
                Ok(r) => Some(r),
                Err(_) => return false,
            }
        };
        let removed = parsed.is_none();
        if !self.keys.apply(account, device, parsed, updated_ms) {
            return false;
        }
        if let Some(store) = self.chanreg.get() {
            // What is held here now: with the one-time keys only this server
            // has.
            let json = self
                .keys
                .record(account, device)
                .and_then(|r| serde_json::to_string(&r).ok());
            store.save_device(account, device, json.as_deref(), updated_ms);
        }
        self.forget_evicted_devices();
        if removed {
            self.forget_device_mail(account, device);
        }
        self.announce_device_changes();
        true
    }

    /// `[multiclient] rejoin`: remember the channels that the account `key`
    /// was in. Not if it is gone by now: a user of a
    /// deleted account may leave long after that.
    pub fn remember_account_channels(
        &self,
        account: &str,
        key: crate::account::AccountKey,
        channels: Vec<String>,
    ) {
        use dashmap::mapref::entry::Entry;
        if channels.is_empty() {
            let _ = self.take_account_channels(account, key);
            return;
        }
        let folded = self.fold(account);
        // (The entry is locked until it is stored, too.)
        let entry = self.account_channels.entry(folded.clone());
        if self.accounts.info(account).is_none_or(|now| now.key != key) {
            return;
        }
        let left = crate::chanreg::AccountChannels {
            account: Some(key),
            channels,
        };
        if let Some(store) = self.chanreg.get() {
            store.save_account_channels(&folded, Some(&left));
        }
        match entry {
            Entry::Occupied(mut known) => {
                known.insert(left);
            }
            Entry::Vacant(free) => {
                free.insert(left);
            }
        }
    }

    /// The channels that the account `key` was last in
    /// (and forget them). Never those of another account of that name.
    #[must_use]
    pub fn take_account_channels(
        &self,
        account: &str,
        key: crate::account::AccountKey,
    ) -> Vec<String> {
        self.forget_account_channels(&self.fold(account), |left| left.account == Some(key))
    }

    /// Forget the channels remembered for the account name `folded` if they
    /// are `those`, and return them.
    fn forget_account_channels(
        &self,
        folded: &str,
        those: impl FnOnce(&crate::chanreg::AccountChannels) -> bool,
    ) -> Vec<String> {
        use dashmap::mapref::entry::Entry;
        let Entry::Occupied(known) = self.account_channels.entry(folded.to_owned()) else {
            return Vec::new();
        };
        if !those(known.get()) {
            return Vec::new();
        }
        if let Some(store) = self.chanreg.get() {
            store.save_account_channels(folded, None);
        }
        known.remove().channels
    }

    /// Forget the channels remembered for the account name `folded`, unless
    /// they are those of the account that has it now.
    fn forget_channels_of_gone_account(&self, folded: &str) {
        let _ = self.forget_account_channels(folded, |left| {
            self.accounts
                .info(folded)
                .is_none_or(|now| left.account != Some(now.key))
        });
    }

    /// [`Server::forget_channels_of_gone_account`] for all names. (The
    /// accounts are all loaded.) What an earlier version stored does not say
    /// which account it is of: from here on, the one there is now.
    pub(crate) fn forget_channels_of_gone_accounts(&self) {
        for mut left in self.account_channels.iter_mut() {
            if left.account.is_none()
                && let Some(now) = self.accounts.info(left.key())
            {
                left.account = Some(now.key);
                if let Some(store) = self.chanreg.get() {
                    store.save_account_channels(left.key(), Some(left.value()));
                }
            }
        }
        let names: Vec<String> = self
            .account_channels
            .iter()
            .map(|e| e.key().clone())
            .collect();
        for folded in names {
            self.forget_channels_of_gone_account(&folded);
        }
    }

    /// Whether `ip` is the address of a trusted WEBIRC gateway (its users are
    /// not checked against DNS blocklists by the gateway's address).
    #[must_use]
    pub fn is_webirc_gateway_ip(&self, ip: &str) -> bool {
        self.webirc
            .read()
            .iter()
            .any(|gw| gw.hosts.iter().any(|h| crate::mask::matches_ip(h, ip)))
    }

    /// Check a client's `PASS` credential against the configured connection
    /// password. `true` when no password is required or the given one matches.
    #[must_use]
    pub fn client_password_ok(&self, given: Option<&str>) -> bool {
        match self.client_password.read().as_deref() {
            None => true,
            Some(required) => given == Some(required),
        }
    }

    /// Set or clear the connection password (config apply / tests).
    pub fn set_client_password(&self, password: Option<String>) {
        *self.client_password.write() = password;
    }

    /// Replace the trusted WEBIRC gateway set (config apply / tests).
    pub fn set_webirc_gateways(&self, gateways: Vec<crate::config::WebircConfig>) {
        *self.webirc.write() = gateways;
    }

    /// Seconds since the server started (`STATS u`).
    #[must_use]
    pub fn uptime_secs(&self) -> u64 {
        now_unix().saturating_sub(self.started_at)
    }

    /// When the server started (Unix seconds).
    #[must_use]
    pub fn started_at(&self) -> u64 {
        self.started_at
    }

    /// Record a departed identity for `WHOWAS` (called on disconnect and on
    /// nick change, with the old nick).
    pub fn record_whowas(&self, nick: &str, user: &str, host: &str, realname: &str) {
        if nick.is_empty() || nick == "*" {
            return;
        }
        let mut ring = self.whowas.lock();
        if ring.len() >= WHOWAS_CAPACITY {
            ring.pop_front();
        }
        ring.push_back(WhowasEntry {
            nick: nick.to_owned(),
            user: user.to_owned(),
            host: host.to_owned(),
            realname: realname.to_owned(),
            departed_at: now_unix(),
        });
    }

    /// Record a channel membership/state event for `draft/event-playback`
    /// replay. Events share the msgid/time machinery of ordinary messages but
    /// are only replayed to clients that negotiated the cap.
    pub fn record_channel_event(
        &self,
        folded: &str,
        display: &str,
        source_mask: &str,
        kind: crate::history::MessageKind,
        text: String,
    ) {
        self.record_channel_event_as(
            folded,
            display,
            source_mask,
            kind,
            text,
            self.history.next_msgid(),
            now_millis(),
        );
    }

    /// [`Server::record_channel_event`] with the msgid and time the live
    /// event already carried (so history and live delivery agree).
    #[allow(clippy::too_many_arguments)]
    pub fn record_channel_event_as(
        &self,
        folded: &str,
        display: &str,
        source_mask: &str,
        kind: crate::history::MessageKind,
        text: String,
        msgid: String,
        time_ms: u64,
    ) {
        // RFC 2811: replaying membership through event-playback must not
        // undo `+q` (members learn nothing of each other) or `+a` (nobody is
        // identifiable) — quiet channels record no events, anonymous ones
        // record them as `anonymous`.
        let (quiet, anonymous) = self.find_channel(folded).map_or((false, false), |c| {
            let d = c.data.lock();
            (d.modes.quiet, d.modes.anonymous)
        });
        if quiet {
            return;
        }
        let anon_mask;
        let source_mask = if anonymous {
            let (n, u, h) = ANONYMOUS;
            anon_mask = format!("{n}!{u}@{h}");
            anon_mask.as_str()
        } else {
            source_mask
        };
        // A KICK names its victim first (`victim reason`).
        let text = if anonymous && kind == crate::history::MessageKind::Kick {
            let reason = text.split_once(' ').map_or("", |(_, reason)| reason);
            format!("{} {reason}", ANONYMOUS.0)
        } else {
            text
        };
        self.record_channel_history(
            folded,
            None,
            Arc::new(crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid,
                time_ms,
                source: source_mask.to_owned(),
                account: None,
                kind,
                target: display.to_owned(),
                text,
            }),
        );
    }

    /// Record a channel message or event, but only for the channel it was
    /// checked against (`channel`; for events without one, whichever is
    /// live): a message that passed its checks before the channel was reaped
    /// and its name re-created must not land in the new channel's history.
    /// The registry's read lock is held while recording, so the re-creation
    /// (which erases the old history under the write lock) cannot interleave.
    pub fn record_channel_history(
        &self,
        folded: &str,
        channel: Option<&Arc<ChannelEntry>>,
        message: Arc<crate::history::StoredMessage>,
    ) {
        // Before the registry: a rename takes them in the same order.
        let _moving = self.history_move.read();
        let live = self.channels.get(folded);
        let Some(live) = live else {
            // Gone (and not renamed: a rename holds `history_move`).
            self.record_gone_channel_history(folded, channel, message);
            return;
        };
        // The registry guard is held through the write, so the channel
        // cannot be reaped and created anew under this name in between.
        if channel.is_none_or(|expected| Arc::ptr_eq(live.value(), expected)) {
            self.history.record(folded, message);
            drop(live);
            return;
        }
        drop(live);
        // Another channel holds the name now: the message's own channel was
        // renamed since it was accepted (a multiline batch is recorded when
        // it closes), and the record follows it to its new name, written
        // while that entry is held. Bound first: the scan's other guards
        // end with this statement.
        let renamed = channel.and_then(|expected| {
            self.channels
                .iter()
                .find(|entry| Arc::ptr_eq(entry.value(), expected))
        });
        if let Some(entry) = renamed {
            self.history.record(entry.key(), message);
            drop(entry);
        }
    }

    /// [`Server::record_channel_history`] for a name no live channel holds.
    /// A message of a known channel (`channel`) follows it if it was renamed;
    /// if it is gone, the record is dropped: a channel under the name now,
    /// or a registration found for it, may be a later channel's, and the
    /// entry cannot tell. (Its sender being a member keeps a channel alive
    /// while it speaks, so this needs an outside sender that left nobody.)
    /// Without a known channel, only a registered name keeps history between
    /// lives, checked and written while the name's slot is held, so no JOIN
    /// creates a channel under it in between.
    fn record_gone_channel_history(
        &self,
        folded: &str,
        channel: Option<&Arc<ChannelEntry>>,
        message: Arc<crate::history::StoredMessage>,
    ) {
        if let Some(expected) = channel {
            let renamed = self
                .channels
                .iter()
                .find(|entry| Arc::ptr_eq(entry.value(), expected));
            if let Some(entry) = renamed {
                self.history.record(entry.key(), message);
                drop(entry);
            }
            return;
        }
        if let Entry::Vacant(slot) = self.channels.entry(folded.to_owned()) {
            if self.is_channel_registered(folded) {
                self.history.record(folded, message);
            }
            drop(slot);
        }
    }

    /// The most recent `WHOWAS` entries for a (folded) nick, newest first.
    #[must_use]
    pub fn whowas_lookup(&self, folded_nick: &str, limit: usize) -> Vec<WhowasEntry> {
        self.whowas
            .lock()
            .iter()
            .rev()
            .filter(|e| self.fold(&e.nick) == folded_nick)
            .take(limit)
            .cloned()
            .collect()
    }

    /// Whether `hostmask`/`ip` may use the operator block `name`
    /// (`ERR_NOOPERHOST`). An unlisted operator or an empty list allows any
    /// host.
    #[must_use]
    pub fn oper_host_allowed(&self, name: &str, hostmasks: &[String], ip: &str) -> bool {
        let blocks = self.oper_blocks.read();
        let Some(masks) = blocks.get(&self.fold(name)).map(|b| &b.hosts) else {
            return true;
        };
        masks.is_empty()
            || masks.iter().any(|m| {
                hostmasks.iter().any(|h| self.user_matches(m, h)) || crate::mask::matches_ip(m, ip)
            })
    }

    /// `(servers, users)` reachable through the directly-linked peer `sid`,
    /// the peer itself included (for `TRACE`).
    #[must_use]
    pub fn counts_behind_link(&self, sid: &str) -> (usize, usize) {
        let servers = 1 + self
            .remote_servers
            .iter()
            .filter(|s| s.sid != sid && self.route_for(&s.sid).as_deref() == Some(sid))
            .count();
        let users = self
            .remote_users
            .iter()
            .filter(|u| self.route_for(&u.server_sid).as_deref() == Some(sid))
            .count();
        (servers, users)
    }

    /// How many links away the server `sid` is, as in `LINKS`.
    #[must_use]
    pub fn hops_to(&self, sid: &str) -> usize {
        let mut count = 1;
        let mut cursor = sid.to_owned();
        while let Some(up) = self.remote_servers.get(&cursor).map(|s| s.uplink.clone()) {
            count += 1;
            cursor = up;
            if count > self.remote_servers.len() + 1 {
                break; // defensive: malformed topology must not spin
            }
        }
        count
    }

    /// Count a connection until the returned guard is dropped (see
    /// [`Server::close_connections`]).
    #[must_use]
    pub fn open_guard(self: &Arc<Self>) -> OpenGuard {
        self.open.fetch_add(1, Ordering::SeqCst);
        OpenGuard(self.clone())
    }

    /// Why every connection has to end now, once the server stops.
    #[must_use]
    pub fn closing(&self) -> tokio::sync::watch::Receiver<Option<String>> {
        self.closing.subscribe()
    }

    /// The server stops: end all links and connections with `reason`, and
    /// wait, but not longer than `grace`, until they are gone. Peers first,
    /// so that they see one split instead of every user leaving.
    pub async fn close_connections(&self, reason: &str, grace: std::time::Duration) {
        self.draining.store(true, Ordering::SeqCst);
        for link in &self.links {
            let squit = crate::s2s::LinkMessage::Squit {
                sid: self.info.sid.clone(),
                reason: reason.to_owned(),
            };
            link.send(squit.to_line());
            link.squit();
        }
        self.closing.send_replace(Some(reason.to_owned()));
        let deadline = tokio::time::Instant::now() + grace;
        while self.open.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// The limit for nick changes: how many, in how many seconds.
    #[must_use]
    pub fn nick_change_limit(&self) -> (usize, u64) {
        *self.nick_change_limit.read()
    }

    /// The configured `ADMIN` texts: location, organisation, contact.
    #[must_use]
    pub fn admin_info(&self) -> [Option<String>; 3] {
        self.admin_info.read().clone()
    }

    /// Configured operator block names, for `STATS o`.
    #[must_use]
    pub fn oper_names(&self) -> Vec<String> {
        self.oper_blocks
            .read()
            .values()
            .map(|block| block.display.clone())
            .collect()
    }

    /// Request a graceful process shutdown (`DIE`). Stores a permit, so the
    /// request is not lost if it fires before the main loop starts waiting.
    pub fn request_shutdown(&self) {
        self.shutdown.notify_one();
    }

    /// Whether the server is draining (refusing new connections).
    #[must_use]
    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::SeqCst)
    }

    /// Begin a drain for a rolling restart: refuse new connections, tell every
    /// local client, wait for them to leave (or disconnect them after
    /// `grace`), wait until every operation accepted for persistence is
    /// committed, then shut down. Returns `false` if a drain was already under
    /// way. [`Server::drain_status`] reports each step.
    pub fn start_drain(self: &Arc<Self>, grace: std::time::Duration) -> bool {
        if self.draining.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.drain_failed_base.store(
            self.history
                .persist_progress()
                .map_or(0, |p| p.failed.load(Ordering::SeqCst)),
            Ordering::SeqCst,
        );
        self.set_drain_phase(DRAIN_CLIENTS);
        tracing::warn!(
            event = "server.drain",
            grace_secs = grace.as_secs(),
            "draining: refusing new connections"
        );
        let notice = |nick: &str| {
            Line::server(&self.info.name)
                .command("NOTICE")
                .param(nick)
                .trailing("This server is restarting; please reconnect (you may be sent to another server)")
                .build()
        };
        for entry in self.by_id.iter() {
            entry.send(notice(&entry.nick()));
        }
        let server = self.clone();
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + grace;
            while tokio::time::Instant::now() < deadline && server.client_count() > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
            for entry in server.by_id.iter() {
                entry.request_kill("Server restarting");
            }
            // Disconnects record QUIT events in channel history: wait for the
            // connections to be torn down before the final flush.
            let gone_by = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            while tokio::time::Instant::now() < gone_by && server.client_count() > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            server.set_drain_phase(DRAIN_PERSISTENCE);
            // The queue is FIFO: once this barrier is acknowledged, everything
            // accepted before it (every local client's last message included)
            // is committed or, after the writer's retries, counted as failed.
            // One barrier is enough: waiting for `pending() == 0` could spin
            // forever while a linked server keeps delivering traffic.
            if let Some(barrier) = server.history.flush_barrier()
                && barrier.await.is_err()
            {
                tracing::error!(
                    event = "server.drain",
                    "the persistence writer stopped before the drain could flush it"
                );
            }
            server.set_drain_phase(DRAIN_COMPLETE);
            tracing::warn!(event = "server.drain", "drain complete; shutting down");
            // Give `ctl drain-wait` a moment to answer before the process exits.
            tokio::time::sleep(DRAIN_LINGER).await;
            server.request_shutdown();
        });
        true
    }

    fn set_drain_phase(&self, phase: u8) {
        self.drain_phase.store(phase, Ordering::SeqCst);
        self.drain_changed.notify_waiters();
    }

    /// Whether a drain has finished every step (the process is about to exit).
    #[must_use]
    pub fn drain_complete(&self) -> bool {
        self.drain_phase.load(Ordering::SeqCst) == DRAIN_COMPLETE
    }

    /// Wait until the drain completes or `timeout` elapses; returns whether it
    /// completed.
    pub async fn wait_for_drain(&self, timeout: std::time::Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let changed = self.drain_changed.notified();
            if self.drain_complete() {
                return true;
            }
            // Phases advance on their own schedule; also re-check periodically.
            let tick = std::time::Duration::from_millis(250);
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let _ = tokio::time::timeout(tick.min(deadline - now), changed).await;
        }
    }

    /// A machine-readable drain report: are new connections accepted, how
    /// many clients remain, is everything accepted for persistence committed,
    /// and — while draining — which step is still open. No nicknames or
    /// channel names.
    #[must_use]
    pub fn drain_status(&self) -> serde_json::Value {
        let phase = self.drain_phase.load(Ordering::SeqCst);
        let clients = self.client_count();
        let persistence = match self.history.persist_progress() {
            Some(p) => {
                let pending = p.pending();
                let failed = p.failed.load(Ordering::SeqCst);
                let base = self.drain_failed_base.load(Ordering::SeqCst);
                let stopped = p.writer_stopped.load(Ordering::SeqCst);
                // A stopped writer will never commit what is still pending:
                // during a drain that is lost, not "in progress".
                let lost = if stopped { pending } else { 0 };
                serde_json::json!({
                    "enabled": true,
                    "enqueued": p.enqueued.load(Ordering::SeqCst),
                    "committed": p.committed.load(Ordering::SeqCst),
                    "pending": pending,
                    "failed": failed,
                    "failed_during_drain": if phase == DRAIN_SERVING { 0 } else { failed.saturating_sub(base).saturating_add(lost) },
                    "retrying": p.retrying.load(Ordering::SeqCst),
                    "writer_stopped": stopped,
                    "settled": pending == 0 && !stopped,
                })
            }
            None => serde_json::json!({"enabled": false, "pending": 0, "settled": true}),
        };
        let phase_name = match phase {
            DRAIN_CLIENTS => "disconnecting_clients",
            DRAIN_PERSISTENCE => "flushing_persistence",
            DRAIN_COMPLETE => "complete",
            _ => "serving",
        };
        let waiting_for = match phase {
            DRAIN_CLIENTS => Some("clients"),
            DRAIN_PERSISTENCE => Some("persistence"),
            _ => None,
        };
        serde_json::json!({
            "accepting_connections": !self.is_draining(),
            "draining": self.is_draining(),
            "phase": phase_name,
            "waiting_for": waiting_for,
            "clients": clients,
            "persistence": persistence,
            "complete": phase == DRAIN_COMPLETE,
        })
    }

    /// Record the SQLite database path (persistence on).
    pub fn set_persistence_path(&self, path: PathBuf) {
        let _ = self.persistence_path.set(path);
    }

    /// The SQLite database path, if persistence is on.
    #[must_use]
    pub fn persistence_path(&self) -> Option<&PathBuf> {
        self.persistence_path.get()
    }

    /// Request a graceful shutdown followed by a re-exec of the binary
    /// (`RESTART`).
    pub fn request_restart(&self) {
        self.restart.store(true, Ordering::SeqCst);
        self.request_shutdown();
    }

    /// Whether the pending shutdown is a `RESTART`.
    #[must_use]
    pub fn restart_requested(&self) -> bool {
        self.restart.load(Ordering::SeqCst)
    }

    /// Resolves when a shutdown has been requested via [`Server::request_shutdown`].
    pub async fn shutdown_requested(&self) {
        self.shutdown.notified().await;
    }

    /// A strong handle on this server (always available while `&self` is).
    #[must_use]
    pub fn arc(&self) -> Option<Arc<Server>> {
        self.self_ref.upgrade()
    }

    /// Attach the WebAssembly plugin host.
    pub fn attach_plugins(&self, mut host: crate::plugin::PluginHost) {
        let described = host.take_described();
        let _ = self.plugins.set(host);
        self.apply_plugin_actions(described);
    }

    /// The plugin host, if any plugins are loaded.
    #[must_use]
    pub fn plugins(&self) -> Option<&crate::plugin::PluginHost> {
        self.plugins.get().filter(|host| !host.is_empty())
    }

    /// The plugin host, if `[plugins]` is configured: also one without any
    /// plugin, into which some can be loaded.
    #[must_use]
    pub fn plugin_host(&self) -> Option<&crate::plugin::PluginHost> {
        self.plugins.get()
    }

    /// Execute the actions plugins queued during a hook call. This runs after
    /// the sandboxed call returned; server-originated output does not re-enter
    /// the plugin hooks, so plugins cannot feed themselves an event loop.
    pub fn apply_plugin_actions(&self, actions: Vec<crate::plugin::Action>) {
        use crate::plugin::Action;
        for action in actions {
            match action {
                Action::Notice { target, text } => self.plugin_say(&target, &text, true),
                Action::Message { target, text } => self.plugin_say(&target, &text, false),
                Action::Kick {
                    channel,
                    nick,
                    reason,
                } => self.plugin_kick(&channel, &nick, &reason),
                Action::Mode {
                    channel,
                    flags,
                    args,
                } => self.plugin_mode(&channel, &flags, &args),
                Action::Topic { channel, text } => self.plugin_topic(&channel, &text),
                Action::Kline {
                    mask,
                    reason,
                    set_by,
                } => self.plugin_ban(crate::bans::BanKind::Kline, &mask, &reason, &set_by),
                Action::Gline {
                    mask,
                    reason,
                    set_by,
                } => self.plugin_ban(crate::bans::BanKind::Gline, &mask, &reason, &set_by),
                Action::Connect { plugin, name } => {
                    let outcome = match self.connect_link(&name) {
                        Ok(_) => "dialling".to_owned(),
                        Err(err) => format!("refused: {err}"),
                    };
                    self.audit_plugin_action(&plugin, "connect", &name, &outcome, true);
                }
                Action::Squit {
                    plugin,
                    server,
                    reason,
                } => {
                    let outcome = match self.squit_link(&server, &reason) {
                        Some(name) => format!("closed link to {name}"),
                        None => "refused: not a directly-linked server".to_owned(),
                    };
                    self.audit_plugin_action(&plugin, "squit", &server, &outcome, true);
                }
                Action::Http {
                    plugin,
                    id,
                    method,
                    url,
                    headers,
                    body,
                } => {
                    self.audit_plugin_action(&plugin, "http", &url, "sent", false);
                    self.plugin_http(plugin, id, method, url, headers, body);
                }
                Action::BotJoin { plugin, channel } => {
                    self.audit_plugin_action(&plugin, "bot_join", &channel, "queued", false);
                    self.bots
                        .send(&plugin, crate::bot::BotCommand::Join(channel));
                }
                Action::BotPart {
                    plugin,
                    channel,
                    reason,
                } => {
                    self.audit_plugin_action(&plugin, "bot_part", &channel, "queued", false);
                    self.bots
                        .send(&plugin, crate::bot::BotCommand::Part(channel, reason));
                }
                Action::BotSay {
                    plugin,
                    target,
                    text,
                    reply_to,
                    notice,
                    context,
                    workflow,
                } => {
                    self.audit_plugin_action(&plugin, "bot_say", &target, "queued", false);
                    self.bots.send(
                        &plugin,
                        crate::bot::BotCommand::Say {
                            target,
                            text,
                            reply_to,
                            notice,
                            context,
                            workflow,
                        },
                    );
                }
                Action::BotCommands {
                    plugin,
                    instance,
                    list,
                } => {
                    self.audit_plugin_action(&plugin, "bot_commands", "", "queued", false);
                    // (Not if it was replaced or unloaded since it said so.)
                    self.bots.describe(&plugin, instance, list);
                }
                Action::BotWorkflow { plugin, report } => {
                    let target = report.target().unwrap_or_default();
                    self.audit_plugin_action(&plugin, "bot_workflow", target, "queued", false);
                    self.bots
                        .send(&plugin, crate::bot::BotCommand::Workflow(report));
                }
            }
        }
    }

    /// Bring up the configured link `name` now (operator `CONNECT`, `ctl
    /// connect`, plugin `connect`). One attempt; its outcome is logged.
    ///
    /// # Errors
    ///
    /// Returns why the link cannot be dialled.
    pub fn connect_link(&self, name: &str) -> Result<String, String> {
        let server = self
            .arc()
            .ok_or_else(|| "server is shutting down".to_owned())?;
        let peer = self
            .link_config_by_name(name)
            .ok_or_else(|| format!("no configured link named {name}"))?;
        if peer.connect.is_none() {
            return Err(format!("{} is accept-only (no address)", peer.name));
        }
        if self.direct_link(&peer.name).is_some() {
            return Err(format!("{} is already linked", peer.name));
        }
        let client_config = self
            .link_client_config()
            .ok_or_else(|| "link TLS is not configured".to_owned())?;
        let peer_name = peer.name.clone();
        self.clear_link_admin_down(&peer_name);
        let name_out = peer_name.clone();
        tokio::spawn(async move {
            match crate::link::connect_now(peer, server, client_config).await {
                Ok(()) => tracing::info!(peer = %peer_name, "dialled link closed"),
                Err(err) => tracing::warn!(peer = %peer_name, %err, "link dial failed"),
            }
        });
        Ok(name_out)
    }

    /// Send a server NOTICE to every local IRC operator.
    pub fn notice_opers(&self, text: &str) {
        for entry in self.by_id.iter() {
            let (oper, nick) = {
                let d = entry.data.lock();
                (d.oper, d.nick.clone())
            };
            if oper {
                entry.send_line(
                    Line::server(&self.info.name)
                        .command("NOTICE")
                        .param(&nick)
                        .trailing(text),
                );
            }
        }
    }

    /// Send a server NOTICE to local registered users (services excluded):
    /// everyone, or only the client whose folded nickname is `only`.
    /// Returns how many users it was queued for: an always-on user with no
    /// open connection is skipped (a server NOTICE is not kept for later).
    pub fn notice_local(&self, only: Option<&str>, text: &str) -> usize {
        let targets: Vec<Arc<ClientEntry>> = match only {
            Some(folded) => self.find_client(folded).into_iter().collect(),
            None => self.clients_snapshot(),
        };
        targets
            .iter()
            .filter(|entry| self.notice_entry(entry, text) == NoticeOutcome::Queued)
            .count()
    }

    /// Send a server NOTICE to one local user (all its open connections).
    pub fn notice_entry(&self, entry: &Arc<ClientEntry>, text: &str) -> NoticeOutcome {
        let (registered, service, nick) = {
            let d = entry.data.lock();
            (d.registered, d.service, d.nick.clone())
        };
        if !registered || service || entry.live_connections() == 0 {
            return NoticeOutcome::NoUser;
        }
        // `:<server> NOTICE <nick> :<text>\r\n` within 512 bytes: a long
        // text goes out as several lines, split between characters.
        let budget = 512usize
            .saturating_sub(self.info.name.len() + nick.len() + 14)
            .max(64);
        let lines: Vec<Bytes> = split_utf8(text, budget)
            .into_iter()
            .map(|chunk| {
                Line::server(&self.info.name)
                    .command("NOTICE")
                    .param(&nick)
                    .trailing(chunk)
                    .build()
            })
            .collect();
        // Queued only if some connection took the whole notice: one that
        // closed meanwhile takes nothing, and a SendQ that overflows drops
        // it (and closes that connection).
        let mut took = false;
        for conn in entry.connections() {
            took |= lines.iter().all(|line| conn.try_send_direct(line.clone()));
        }
        if took {
            NoticeOutcome::Queued
        } else {
            NoticeOutcome::NotQueued
        }
    }

    /// Count a plugin action and, for network-layer ones, write the audit
    /// trail: a `plugin.action` log event and a notice to every operator.
    fn audit_plugin_action(
        &self,
        plugin: &str,
        action: &'static str,
        detail: &str,
        outcome: &str,
        network: bool,
    ) {
        self.metrics
            .plugin_actions
            .entry((plugin.to_owned(), action))
            .or_default()
            .fetch_add(1, Ordering::Relaxed);
        if network {
            tracing::warn!(event = "plugin.action", %plugin, %action, %detail, %outcome, "plugin network action");
            self.notice_opers(&format!("Plugin {plugin}: {action} {detail} — {outcome}"));
        } else {
            self.snotice(
                crate::oper::Watch::Plugin,
                &format!("{plugin}: {action} {detail} — {outcome}"),
            );
        }
    }

    /// Run a plugin's outbound HTTP request off the hot path, then hand the
    /// result to the plugin's `ferrix_on_http_response` hook.
    #[allow(clippy::too_many_arguments)]
    fn plugin_http(
        &self,
        plugin: String,
        id: u32,
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: Option<String>,
    ) {
        let Some(server) = self.arc() else { return };
        tokio::spawn(async move {
            let header_refs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            let limits = crate::netclient::Limits {
                timeout: std::time::Duration::from_secs(30),
                max_body: crate::plugin::MAX_HTTP_RESPONSE_BYTES,
            };
            let result = crate::netclient::request(
                &method,
                &url,
                &header_refs,
                body.as_deref().map(str::as_bytes),
                limits,
            )
            .await;
            let payload = match result {
                Ok(resp) => {
                    let headers: serde_json::Map<String, serde_json::Value> = resp
                        .headers
                        .iter()
                        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                        .collect();
                    serde_json::json!({
                        "id": id,
                        "status": resp.status,
                        "headers": headers,
                        "body": String::from_utf8_lossy(&resp.body),
                    })
                }
                Err(err) => serde_json::json!({"id": id, "error": err.to_string()}),
            };
            if let Some(plugins) = server.plugins() {
                let outcome = plugins.on_http_response(&plugin, id, &payload.to_string());
                server.apply_plugin_actions(outcome.actions);
            }
        });
    }

    /// Deliver a plugin-queued server NOTICE or PRIVMSG to a channel or a
    /// local nick. Unknown targets are dropped (the plugin already got its
    /// return code; the world may simply have moved on since).
    ///
    /// Channel output is relayed to the peers that hold members, so a
    /// plugin's moderation notice reaches the whole channel and not just the
    /// members that happen to sit on this node.
    fn plugin_say(&self, target: &str, text: &str, notice: bool) {
        let command = if notice { "NOTICE" } else { "PRIVMSG" };
        let folded = self.fold(target);
        if self.is_channel(target) {
            let Some(channel) = self.find_channel(&folded) else {
                return;
            };
            let display = channel.data.lock().name.clone();
            let now_ms = now_millis();
            let msgid = self.history.next_msgid();
            let body = Line::server(&self.info.name)
                .command(command)
                .param(&display)
                .trailing(text)
                .body();
            let event = crate::deliver::Event::new(body)
                .with_time(format_server_time(now_ms))
                .with_msgid(msgid.clone());
            crate::deliver::to_channel(&channel, &event, None);
            self.record_channel_history(
                &folded,
                Some(&channel),
                Arc::new(crate::history::StoredMessage {
                    withheld_from: None,
                    tags: None,
                    bot: false,
                    msgid: msgid.clone(),
                    time_ms: now_ms,
                    source: self.info.name.clone(),
                    account: None,
                    kind: if notice {
                        crate::history::MessageKind::Notice
                    } else {
                        crate::history::MessageKind::PrivMsg
                    },
                    target: display.clone(),
                    text: text.to_owned(),
                }),
            );
            self.relay_channel_message(
                &self.info.name,
                &display,
                notice,
                Some(msgid),
                Some(now_ms),
                None,
                text,
                None,
            );
        } else if let Some(entry) = self.find_client(&folded) {
            // Tagged and recorded like the same message to a user on a linked
            // server (which the receiving node records in the pair history), so
            // CHATHISTORY replay and msgid references do not depend on which
            // side of a link the recipient happens to sit on.
            let now_ms = now_millis();
            let msgid = self.history.next_msgid();
            let target_nick = entry.nick();
            let body = Line::server(&self.info.name)
                .command(command)
                .param(&target_nick)
                .trailing(text)
                .body();
            let event = crate::deliver::Event::new(body)
                .with_time(format_server_time(now_ms))
                .with_msgid(msgid.clone());
            crate::deliver::to_client(&entry, &event);
            self.history.record(
                &self.dm_key(&self.info.name, &folded),
                Arc::new(crate::history::StoredMessage {
                    withheld_from: None,
                    tags: None,
                    bot: false,
                    msgid,
                    time_ms: now_ms,
                    source: self.info.name.clone(),
                    account: None,
                    kind: if notice {
                        crate::history::MessageKind::Notice
                    } else {
                        crate::history::MessageKind::PrivMsg
                    },
                    target: target_nick,
                    text: text.to_owned(),
                }),
            );
        } else if let Some(user) = self.find_remote_user(&folded) {
            // A user on a linked server: route the message towards them.
            // `UserMessage.target` is resolved as a nickname by the receiving
            // server (see `deliver_remote_message`), not as a UID.
            let msg = crate::s2s::LinkMessage::UserMessage {
                source: self.info.name.clone(),
                target: user.nick.clone(),
                notice,
                msgid: Some(self.history.next_msgid()),
                time_ms: Some(now_millis()),
                tags: None,
                text: text.to_owned(),
            };
            self.send_towards(&user.server_sid, msg.to_line());
        }
    }

    /// Remove a user from a channel on a plugin's behalf, as the server, and
    /// tell the peers. The target may be local or on a linked server.
    fn plugin_kick(&self, channel: &str, nick: &str, reason: &str) {
        let Some(entry) = self.find_channel(&self.fold(channel)) else {
            return;
        };
        let display = entry.data.lock().name.clone();
        let folded_nick = self.fold(nick);
        let uid = if let Some(client) = self.find_client(&folded_nick) {
            self.local_uid(client.id)
        } else if let Some(user) = self.find_remote_user(&folded_nick) {
            user.uid
        } else {
            return;
        };
        self.relay_ordered(|| {
            self.remote_kick(&display, "*", &uid, reason);
            if !self.links.is_empty() {
                let msg = crate::s2s::LinkMessage::Skick {
                    channel: display,
                    source: self.info.name.clone(),
                    target: uid,
                    reason: reason.to_owned(),
                };
                self.propagate_to_links(&msg.to_line());
            }
        });
    }

    /// Apply a channel mode change on a plugin's behalf, as the server. `o`/`v`
    /// arguments arrive as nicks and are translated to network UIDs for the
    /// wire; an unresolvable target cancels the whole change rather than
    /// applying half of it.
    /// Apply a channel mode change *as the server* (administrative tools):
    /// the same path plugin mode actions take — parsed and bounded, `o`/`v`
    /// nicks resolved, announced locally and propagated over S2S.
    pub fn server_mode(&self, channel: &str, flags: &str, args: &[String]) {
        self.plugin_mode(channel, flags, args);
    }

    fn plugin_mode(&self, channel: &str, flags: &str, args: &[String]) {
        let Some(entry) = self.find_channel(&self.fold(channel)) else {
            return;
        };
        let display = entry.data.lock().name.clone();
        let mut wire: Vec<String> = Vec::with_capacity(args.len());
        let mut rest = args.iter();
        let mut adding = true;
        for c in flags.chars() {
            match c {
                '+' => adding = true,
                '-' => adding = false,
                'o' | 'v' => {
                    let Some(nick) = rest.next() else { return };
                    let folded = self.fold(nick);
                    if let Some(client) = self.find_client(&folded) {
                        wire.push(self.local_uid(client.id));
                    } else if let Some(user) = self.find_remote_user(&folded) {
                        wire.push(user.uid);
                    } else {
                        return;
                    }
                }
                // `-k`/`-l` carry no argument, matching the client-side parser.
                'k' | 'l' => {
                    if adding {
                        let Some(arg) = rest.next() else { return };
                        wire.push(arg.clone());
                    }
                }
                'b' | 'e' | 'I' => {
                    let Some(arg) = rest.next() else { return };
                    let mask = match timedban::read(arg, adding) {
                        Some(Ok(entry)) => entry,
                        Some(Err(_)) => return,
                        None => crate::command::normalize_ban_mask(arg),
                    };
                    if adding && mask.len() > max_list_mask_len(&display) {
                        return;
                    }
                    wire.push(mask);
                }
                _ => {}
            }
        }
        self.server_mode_on_wire(&display, flags, &wire);
    }

    /// Remove the bans, mutes and exceptions whose end has come, and tell the
    /// channels and the linked servers. Other servers do this themselves, but
    /// older ones and TS6 servers wait for us.
    pub fn end_timed_bans(&self) {
        let mut ended = Vec::new();
        for channel in self.channels.iter() {
            let d = channel.data.lock();
            for (letter, list) in [('b', &d.bans), ('e', &d.exceptions), ('I', &d.invex)] {
                let over: Vec<String> = list
                    .iter()
                    .filter(|entry| timedban::in_force(&entry.mask).is_none())
                    .map(|entry| entry.mask.clone())
                    .collect();
                if !over.is_empty() {
                    ended.push((d.name.clone(), letter, over));
                }
            }
        }
        for (name, letter, over) in ended {
            for some in over.chunks(LIST_LINE_ENTRIES) {
                let flags = format!("-{}", letter.to_string().repeat(some.len()));
                self.server_mode_on_wire(&name, &flags, some);
            }
        }
    }

    /// The mode change of a peer without what takes away an entry with an end
    /// that is gone here already, because it was over: the peers behind us
    /// have been told before. (Told again, a TS6 server could lift a ban that
    /// was set anew.) `None` if there is no such thing in it.
    pub(crate) fn without_ended(
        &self,
        channel: &str,
        flags: &str,
        args: &[String],
    ) -> Option<(String, Vec<String>)> {
        let channel = self.find_channel(&self.fold(channel))?;
        let d = channel.data.lock();
        let mut accum = ModeAccum::default();
        let mut kept = Vec::with_capacity(args.len());
        let mut added = Vec::new();
        let (mut adding, mut rest) = (true, args.iter());
        for letter in flags.chars() {
            let list = match letter {
                '+' | '-' => {
                    adding = letter == '+';
                    continue;
                }
                'b' => Some(&d.bans),
                'e' => Some(&d.exceptions),
                'I' => Some(&d.invex),
                _ => None,
            };
            let takes_arg = list.is_some()
                || matches!(letter, 'o' | 'v')
                || (adding && matches!(letter, 'k' | 'l'));
            let arg = if takes_arg { rest.next() } else { None };
            if let (Some(list), Some(mask)) = (list, arg) {
                let mut here = list.iter().map(|ban| &ban.mask).chain(
                    added
                        .iter()
                        .filter(|(l, _)| *l == letter)
                        .map(|(_, mask)| *mask),
                );
                if adding {
                    added.push((letter, mask));
                } else if timedban::split(mask).is_some()
                    && !here.any(|entry| entry.eq_ignore_ascii_case(mask))
                {
                    continue;
                }
            }
            accum.push(adding, letter);
            kept.extend(arg.cloned());
        }
        (kept.len() < args.len()).then_some((accum.flags, kept))
    }

    /// The modes of a TS6 peer, which knows no ends: it means our entry with
    /// an end when it names the mask of one. So it can lift it, but does not
    /// make it last for ever by naming it in a burst.
    pub(crate) fn with_ends(
        &self,
        channel: &str,
        flags: &str,
        args: Vec<String>,
    ) -> (String, Vec<String>) {
        let Some(channel) = self.find_channel(&self.fold(channel)) else {
            return (flags.to_owned(), args);
        };
        let d = channel.data.lock();
        let mut accum = ModeAccum::default();
        let mut out = Vec::with_capacity(args.len());
        let mut lifted = HashSet::new();
        let (mut adding, mut rest) = (true, args.into_iter());
        for letter in flags.chars() {
            let list = match letter {
                '+' | '-' => {
                    adding = letter == '+';
                    continue;
                }
                'b' => &d.bans,
                'e' => &d.exceptions,
                'I' => &d.invex,
                _ => {
                    accum.push(adding, letter);
                    if matches!(letter, 'o' | 'v') || (adding && matches!(letter, 'k' | 'l')) {
                        out.extend(rest.next());
                    }
                    continue;
                }
            };
            let Some(mask) = rest.next() else { continue };
            let entry = list
                .iter()
                .map(|ban| &ban.mask)
                .filter(|entry| !lifted.contains(&(letter, (*entry).clone())))
                .find(|entry| {
                    timedban::split(entry).is_some_and(|(_, m)| m.eq_ignore_ascii_case(&mask))
                });
            match entry {
                Some(_) if adding => {}
                Some(entry) => {
                    accum.push(false, letter);
                    out.push(entry.clone());
                    lifted.insert((letter, entry.clone()));
                }
                None => {
                    accum.push(adding, letter);
                    out.push(mask);
                }
            }
        }
        (accum.flags, out)
    }

    /// [`Self::server_mode`] with UIDs, not nicks, as arguments of `o` and `v`.
    fn server_mode_on_wire(&self, display: &str, flags: &str, wire: &[String]) {
        let _order = self.relay_order();
        // Locally `*` renders as this server's own name; the propagated frame
        // names it explicitly so peers attribute it here and not to themselves.
        let Some((applied_flags, applied_args, applied_wire)) =
            self.apply_mode_change(display, "*", 0, flags, wire)
        else {
            return;
        };
        self.record_channel_event(
            &self.fold(display),
            display,
            &self.info.name,
            crate::history::MessageKind::Mode,
            mode_text(&applied_flags, &applied_args),
        );
        if !self.links.is_empty() {
            let msg = crate::s2s::LinkMessage::Smode {
                channel: display.to_owned(),
                source: self.info.name.clone(),
                ts: self.channel_ts(display),
                flags: applied_flags,
                args: applied_wire,
            };
            self.propagate_to_links(&msg.to_line());
        }
    }

    /// Set (or clear) a channel topic on a plugin's behalf, as the server.
    fn plugin_topic(&self, channel: &str, text: &str) {
        let Some(entry) = self.find_channel(&self.fold(channel)) else {
            return;
        };
        let _order = self.relay_order();
        // Always newer than the topic it replaces: a TS6 peer compares the
        // times of a server's topic change and would skip one from the same
        // second.
        let (display, set_at) = {
            let d = entry.data.lock();
            let before = d.topic.as_ref().map_or(0, |topic| topic.set_at);
            (d.name.clone(), now_unix().max(before.saturating_add(1)))
        };
        self.remote_topic(&display, "*", &self.info.name, set_at, text);
        self.record_channel_event(
            &self.fold(&display),
            &display,
            &self.info.name,
            crate::history::MessageKind::Topic,
            text.to_owned(),
        );
        if !self.links.is_empty() {
            let msg = crate::s2s::LinkMessage::Stopic {
                ts: self.channel_ts(&display),
                channel: display,
                source: self.info.name.clone(),
                set_by: self.info.name.clone(),
                set_at,
                text: text.to_owned(),
            };
            self.propagate_to_links(&msg.to_line());
        }
    }

    /// Set a ban on a plugin's behalf. There is nobody to confirm it, so a
    /// mask that hits everybody is refused.
    fn plugin_ban(&self, kind: crate::bans::BanKind, mask: &str, reason: &str, set_by: &str) {
        let plugin = set_by.trim_start_matches("plugin:");
        let network = kind == crate::bans::BanKind::Gline;
        let mask = match crate::bans::normalize(kind, mask) {
            Ok(mask) if crate::bans::is_too_wide(kind, &mask) => {
                Err(format!("refused: {mask} matches everybody"))
            }
            Ok(mask) => Ok(mask),
            Err(err) => Err(format!("refused: {err}")),
        };
        let outcome = match &mask {
            Ok(mask) => {
                let placed = self.place_ban(kind, mask, reason, set_by, None);
                format!("applied, {} local user(s) disconnected", placed.affected)
            }
            Err(err) => err.clone(),
        };
        self.audit_plugin_action(
            plugin,
            kind.as_str(),
            mask.as_deref().unwrap_or("*"),
            &outcome,
            network || mask.is_err(),
        );
    }

    /// Attach the hot-swappable TLS configuration (so `REHASH` can reload certs).
    pub fn attach_tls(&self, tls: Arc<crate::tls::SharedServerTls>) {
        let _ = self.tls.set(tls);
    }

    /// The hot-swappable TLS configuration, if TLS listeners are wired up.
    #[must_use]
    pub fn tls(&self) -> Option<&Arc<crate::tls::SharedServerTls>> {
        self.tls.get()
    }

    /// Set the TLS client config used for operator-initiated outbound links.
    pub fn attach_link_client(&self, config: Arc<rustls::ClientConfig>) {
        *self.link_client_config.write() = Some(config);
    }

    /// The TLS client config for operator `CONNECT`, if links are configured.
    #[must_use]
    pub fn link_client_config(&self) -> Option<Arc<rustls::ClientConfig>> {
        self.link_client_config.read().clone()
    }

    /// A configured link definition matching `name` (case-insensitive), for
    /// operator `CONNECT`.
    #[must_use]
    pub fn link_config_by_name(&self, name: &str) -> Option<crate::config::LinkConfig> {
        self.link_configs
            .read()
            .iter()
            .find(|l| l.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// The names of the configured links (`/metrics`).
    #[must_use]
    pub fn configured_link_names(&self) -> Vec<String> {
        self.link_configs
            .read()
            .iter()
            .map(|l| l.name.clone())
            .collect()
    }

    /// Replace the configured links (tests; the daemon goes through
    /// [`Server::apply_config`]).
    #[cfg(test)]
    pub(crate) fn set_link_configs(&self, links: Vec<crate::config::LinkConfig>) {
        *self.link_configs.write() = links;
    }

    /// The configured link definition pinning `fingerprint` (lowercase hex
    /// SHA-256), for matching an inbound link's client certificate against the
    /// current (`REHASH`-reloaded) `[[links]]`.
    #[must_use]
    pub fn link_config_by_fingerprint(
        &self,
        fingerprint: &str,
    ) -> Option<crate::config::LinkConfig> {
        let now = now_millis();
        self.link_configs
            .read()
            .iter()
            .find(|l| l.accepts(fingerprint, now))
            .cloned()
    }

    /// The configured link whose *rotated-out* pin is `fingerprint` (its
    /// transition has ended), for a precise refusal message.
    #[must_use]
    pub fn link_with_expired_pin(&self, fingerprint: &str) -> Option<crate::config::LinkConfig> {
        let now = now_millis();
        self.link_configs
            .read()
            .iter()
            .find(|l| l.pin_match(fingerprint, now) == Some(crate::config::PinMatch::Expired))
            .cloned()
    }

    /// Resolve `target` (a SID or a server name, case-insensitive) to a directly
    /// linked peer's handle.
    #[must_use]
    pub fn direct_link(&self, target: &str) -> Option<LinkHandle> {
        if let Some(handle) = self.links.get(target) {
            return Some(handle.clone());
        }
        self.links
            .iter()
            .find(|handle| handle.name.eq_ignore_ascii_case(target))
            .map(|handle| handle.clone())
    }

    /// Operator `SQUIT`: tear down the directly-linked peer named (or SID'd) by
    /// `target`. Notifies the peer, then asks the local read loop to unwind
    /// (which runs the usual [`Server::drop_link`] netsplit). Returns the peer's
    /// server name if a matching direct link existed.
    pub fn squit_link(&self, target: &str, reason: &str) -> Option<String> {
        let handle = self.direct_link(target)?;
        // Tell the peer we are dropping it (it sees this as an SQUIT for our SID
        // and unwinds its own side), then stop our read loop locally.
        let squit = crate::s2s::LinkMessage::Squit {
            sid: self.info.sid.clone(),
            reason: reason.to_owned(),
        };
        handle.send(squit.to_line());
        handle.squit();
        // Keep the link down: the config-driven reconnect loop consults this
        // and exits instead of re-dialing 30 seconds later.
        self.links_admin_down.lock().insert(handle.name.clone());
        Some(handle.name.clone())
    }

    /// Whether an operator `SQUIT` has taken this peer down (blocks the
    /// config-driven reconnect loop until `CONNECT` clears it).
    #[must_use]
    pub fn link_admin_down(&self, name: &str) -> bool {
        self.links_admin_down.lock().contains(name)
    }

    /// Clear a peer's administrative-down mark (operator `CONNECT`).
    pub fn clear_link_admin_down(&self, name: &str) {
        self.links_admin_down.lock().remove(name);
    }

    /// The S2S UID for a local client (this server's SID + the client id).
    #[must_use]
    pub fn local_uid(&self, client_id: u64) -> String {
        format!("{}{}", self.info.sid, client_id)
    }

    /// The local client a UID of this server's namespace names.
    #[must_use]
    pub fn client_by_uid(&self, uid: &str) -> Option<Arc<ClientEntry>> {
        let id = uid.strip_prefix(&self.info.sid)?.parse::<u64>().ok()?;
        self.client_by_id(id)
    }

    /// Register a newly-established peer link.
    pub fn register_link(&self, handle: LinkHandle) {
        self.links.insert(handle.sid.clone(), handle);
    }

    /// Register a peer link only if it keeps the network a tree. A link to a
    /// server whose SID or name is already present — our own identity, a
    /// directly-linked peer, or a server reachable through another peer — would
    /// close a cycle, so it is refused with a reason for the `ERROR` line.
    /// On success the peer's route is claimed atomically (`sid → sid`), so a
    /// racing introduction of the same SID through another link loses.
    ///
    /// # Errors
    ///
    /// Returns the refusal reason when the peer is already in the network.
    pub fn try_register_link(&self, handle: LinkHandle) -> Result<(), String> {
        if handle.sid == self.info.sid || handle.name.eq_ignore_ascii_case(&self.info.name) {
            return Err(format!(
                "Server {} ({}) is our own identity",
                handle.name, handle.sid
            ));
        }
        if let Some(existing) = self.server_name_owner(&handle.name)
            && existing != handle.sid
        {
            return Err(format!(
                "Server {} already exists (SID {existing}) — link would create a loop",
                handle.name
            ));
        }
        // Atomic claim: whichever path announces this SID first owns the route.
        match self.remote_routes.entry(handle.sid.clone()) {
            Entry::Occupied(o) => {
                return Err(format!(
                    "Server {} ({}) is already reachable via {} — link would create a loop",
                    handle.name,
                    handle.sid,
                    o.get()
                ));
            }
            Entry::Vacant(v) => {
                v.insert(handle.sid.clone());
            }
        }
        self.links.insert(handle.sid.clone(), handle);
        Ok(())
    }

    /// The SID that currently owns `name` (a direct peer or a known multi-hop
    /// server), if any. Server names are unique network-wide.
    fn server_name_owner(&self, name: &str) -> Option<String> {
        if let Some(link) = self
            .links
            .iter()
            .find(|l| l.name.eq_ignore_ascii_case(name))
        {
            return Some(link.sid.clone());
        }
        self.remote_servers
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
            .map(|s| s.sid.clone())
    }

    /// Accept a topology introduction (`SSERVER`) arriving from `peer_sid`.
    /// Refused — with a reason suitable for an `ERROR` line, upon which the
    /// announcing link should be dropped — when the introduced server is
    /// already known through another path (a cycle) or clashes with our own
    /// identity or an existing server name.
    ///
    /// # Errors
    ///
    /// Returns the refusal reason when the introduction would close a cycle.
    pub fn accept_remote_server(&self, peer_sid: &str, server: RemoteServer) -> Result<(), String> {
        if server.sid == self.info.sid || server.name.eq_ignore_ascii_case(&self.info.name) {
            return Err(format!(
                "Server {} ({}) is our own identity — cycle detected",
                server.name, server.sid
            ));
        }
        if let Some(existing) = self.server_name_owner(&server.name)
            && existing != server.sid
        {
            return Err(format!(
                "Server {} already exists (SID {existing}) — cycle detected",
                server.name
            ));
        }
        if !self.route_authorize(peer_sid, &server.sid) {
            let via = self
                .remote_routes
                .get(&server.sid)
                .map_or_else(|| "another link".to_owned(), |o| o.clone());
            return Err(format!(
                "Server {} ({}) is already reachable via {via} — cycle detected",
                server.name, server.sid
            ));
        }
        self.remote_servers.insert(server.sid.clone(), server);
        Ok(())
    }

    /// The direct peer that owns the route for `sid`, if known.
    #[must_use]
    pub fn route_owner(&self, sid: &str) -> Option<String> {
        self.remote_routes.get(sid).map(|o| o.clone())
    }

    /// A snapshot of the known multi-hop servers (for topology bursts).
    #[must_use]
    pub fn remote_servers_snapshot(&self) -> Vec<RemoteServer> {
        self.remote_servers.iter().map(|s| s.clone()).collect()
    }

    /// Split server `sid` and everything behind it (its uplink subtree) off the
    /// network: quit their users from every channel and forget their routes.
    pub fn split_remote_server(&self, sid: &str, reason: &str) {
        // Collect the subtree: `sid` plus every server whose uplink chain
        // passes through it.
        let mut split: HashSet<String> = HashSet::from([sid.to_owned()]);
        loop {
            let more: Vec<String> = self
                .remote_servers
                .iter()
                .filter(|s| split.contains(&s.uplink) && !split.contains(&s.sid))
                .map(|s| s.sid.clone())
                .collect();
            if more.is_empty() {
                break;
            }
            split.extend(more);
        }
        self.remote_servers.retain(|k, _| !split.contains(k));
        self.remote_routes.retain(|k, _| !split.contains(k));
        let uids: Vec<String> = self
            .remote_users
            .iter()
            .filter(|u| split.contains(&u.server_sid))
            .map(|u| {
                self.hold_departed_nick(&u.nick, u.account.as_deref(), false);
                u.uid.clone()
            })
            .collect();
        let batch = self.net_batch("netsplit");
        crate::deliver::with_net_batch(&batch, || {
            for uid in uids {
                crate::calls::remote_user_gone(self, &uid, true);
                self.remote_quit(&uid, reason);
            }
        });
        batch.close();
        self.services.remove_servers(&split);
    }

    /// Announce a newly-linked direct peer to every *other* link, so the whole
    /// network learns the topology (and can refuse loop-closing links).
    pub fn announce_link_to_others(&self, handle: &LinkHandle) {
        let msg = crate::s2s::LinkMessage::Sserver {
            name: handle.name.clone(),
            sid: handle.sid.clone(),
            uplink: self.info.sid.clone(),
            description: handle.description.clone(),
        };
        self.forward_to_links(&handle.sid, &msg.to_line());
    }

    /// A fresh `netsplit`/`netjoin` batch from this server.
    fn net_batch(&self, kind: &'static str) -> Arc<crate::deliver::NetBatch> {
        crate::deliver::NetBatch::new(self.history.next_msgid(), kind, &self.info.name)
    }

    /// The burst from peer `sid` begins: its JOINs go into a `netjoin` batch.
    /// Returns the batch reference (see [`Server::end_netjoin_ref`]).
    pub fn begin_netjoin(&self, sid: &str) -> String {
        let batch = self.net_batch("netjoin");
        let reference = batch.reference.clone();
        if let Some(old) = self.net_joins.insert(sid.to_owned(), batch) {
            old.close();
        }
        reference
    }

    /// Close peer `sid`'s `netjoin` batch if it is still the one with
    /// `reference` (a safety net for a burst that never signals its end).
    pub fn end_netjoin_ref(&self, sid: &str, reference: &str) {
        if let Some((_, batch)) = self
            .net_joins
            .remove_if(sid, |_, b| b.reference == reference)
        {
            batch.close();
        }
    }

    /// The burst from peer `sid` is complete (or the link dropped): close
    /// its `netjoin` batch.
    pub fn end_netjoin(&self, sid: &str) {
        if let Some((_, batch)) = self.net_joins.remove(sid) {
            batch.close();
        }
    }

    /// The peer `sid` has sent its whole burst, and gives up a topic with its
    /// channel if `topic_ts`.
    pub fn end_burst(&self, sid: &str, topic_ts: bool) {
        if let Some(link) = self.links.get(sid) {
            link.topic_ts.store(topic_ts, Ordering::SeqCst);
            link.burst_done.store(true, Ordering::SeqCst);
            link.early_umodes.lock().clear();
        }
        self.end_netjoin(sid);
    }

    /// Whether what peer `sid` bursts about a channel (its topic, modes,
    /// lists and invitations, which follow the members) is about one that is
    /// gone by now: every member it had on that side of the network lost a
    /// nick collision with a user on ours. The peer finds the same losers in
    /// our burst and drops the channel, so taking its topic or modes over
    /// would leave them on this side only. A TS6 peer may keep a channel
    /// without members, or a loser under another nick.
    #[must_use]
    pub fn burst_channel_is_gone(&self, sid: &str, channel_name: &str) -> bool {
        if self
            .links
            .get(sid)
            .is_none_or(|link| link.ts6 || link.burst_done.load(Ordering::SeqCst))
        {
            return false;
        }
        let Some(channel) = self.find_channel(&self.fold(channel_name)) else {
            return true;
        };
        let sids: HashSet<String> = {
            let d = channel.data.lock();
            d.remote_members
                .values()
                .map(|m| m.server_sid.clone())
                .collect()
        };
        !sids
            .iter()
            .any(|member| self.route_for(member).as_deref() == Some(sid))
    }

    /// The `netjoin` batch a JOIN by a user on `server_sid` belongs to, if
    /// that server's link is still bursting.
    fn netjoin_for(&self, server_sid: &str) -> Option<Arc<crate::deliver::NetBatch>> {
        let peer = self.remote_routes.get(server_sid).map(|p| p.clone())?;
        self.net_joins.get(&peer).map(|b| b.clone())
    }

    /// A link's read loop ended: its unfinished multiline messages go out,
    /// each with room on the links it goes out on (see
    /// [`Self::flush_remote_batches_of`]), then the netsplit. A link an
    /// operator closed goes at once: its messages go out as
    /// [`Self::drop_link`] sends them, without another wait for room.
    pub async fn end_link(&self, handle: &LinkHandle) {
        if !handle.squit.load(Ordering::SeqCst) {
            self.flush_remote_batches_of(&handle.sid).await;
        }
        self.drop_link(&handle.sid);
    }

    /// Drop a peer link: netsplit — quit all of its users from every channel
    /// and tell the rest of the network the subtree is gone.
    pub fn drop_link(&self, sid: &str) {
        self.links.remove(sid);
        // Multiline messages the peer had not finished are delivered with
        // the lines that arrived (before their senders split off); the
        // link's task did so already, with room for each (see
        // `flush_remote_batches_of`), so any left are ones since.
        self.flush_remote_batches(|batch| batch.origin_sid == sid);
        // Forget every SID that was reachable through this peer, and quit all
        // users behind those SIDs (a whole subtree splits with the peer).
        let split_sids: Vec<String> = self
            .remote_routes
            .iter()
            .filter(|r| r.value() == sid)
            .map(|r| r.key().clone())
            .collect();
        self.remote_routes.retain(|_, owner| owner.as_str() != sid);
        self.remote_servers
            .retain(|k, _| !split_sids.contains(k) && k != sid);
        let uids: Vec<String> = self
            .remote_users
            .iter()
            .filter(|u| u.server_sid == sid || split_sids.contains(&u.server_sid))
            .map(|u| {
                // Every server sees the split, so each holds the departing
                // nicks itself (RFC 2811 nick delay) — no hint needed.
                self.hold_departed_nick(&u.nick, u.account.as_deref(), false);
                u.uid.clone()
            })
            .collect();
        self.end_netjoin(sid);
        let batch = self.net_batch("netsplit");
        crate::deliver::with_net_batch(&batch, || {
            for uid in uids {
                self.remote_quit(&uid, "*.net *.split");
            }
        });
        batch.close();
        let mut gone: HashSet<String> = split_sids.into_iter().collect();
        gone.insert(sid.to_owned());
        self.services.remove_servers(&gone);
        // The rest of the network splits the peer's subtree the same way.
        let squit = crate::s2s::LinkMessage::Squit {
            sid: sid.to_owned(),
            reason: "*.net *.split".to_owned(),
        };
        self.propagate_to_links(&squit.to_line());
    }

    /// Record and/or verify that network SID `sid` is reachable through the
    /// directly-connected peer `peer_sid`. The first peer to announce a SID owns
    /// its route; a later claim from a *different* peer is refused, and our own
    /// SID is never accepted from a peer. Returns `true` if `peer_sid` may speak
    /// for `sid`. This is the S2S origin-enforcement chokepoint: it stops a
    /// linked peer from injecting users or state attributed to another server
    /// (or to us).
    #[must_use]
    pub fn route_authorize(&self, peer_sid: &str, sid: &str) -> bool {
        if sid == self.info.sid {
            return false;
        }
        match self.remote_routes.entry(sid.to_owned()) {
            Entry::Occupied(o) => o.get() == peer_sid,
            Entry::Vacant(v) => {
                v.insert(peer_sid.to_owned());
                true
            }
        }
    }

    /// Whether `peer_sid` is authorised to act for the remote user identified by
    /// `uid` — that user must be on a server routed through this peer. Unknown
    /// or locally-owned uids are refused (the latter is the explicit
    /// network-KILL path, handled separately).
    #[must_use]
    pub fn remote_uid_authorized(&self, peer_sid: &str, uid: &str) -> bool {
        match self.remote_user_by_uid(uid) {
            Some(user) => self
                .remote_routes
                .get(&user.server_sid)
                .is_some_and(|owner| owner.as_str() == peer_sid),
            None => false,
        }
    }

    /// Whether the server `sid` is the peer `peer_sid` or behind it.
    #[must_use]
    pub(crate) fn is_behind_link(&self, peer_sid: &str, sid: &str) -> bool {
        sid == peer_sid || self.route_owner(sid).as_deref() == Some(peer_sid)
    }

    /// The `services` in the `[[links]]` block of the direct link `peer_sid`.
    #[must_use]
    pub(crate) fn services_of_link(&self, peer_sid: &str) -> Vec<String> {
        self.links
            .get(peer_sid)
            .map(|link| link.name.clone())
            .and_then(|name| self.link_config_by_name(&name))
            .map(|config| config.services)
            .unwrap_or_default()
    }

    /// Whether the operator lets the server `sid` behind the link `peer_sid`
    /// log our users in and out.
    #[must_use]
    pub(crate) fn trusts_services(&self, peer_sid: &str, sid: &str) -> bool {
        self.is_behind_link(peer_sid, sid)
            && self.server_name_of_sid(sid).is_some_and(|name| {
                self.services_of_link(peer_sid)
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(&name))
            })
    }

    /// The services server `sid` behind the link `peer_sid` logs the user
    /// `uid` in to `account` (as [`crate::ts6::account_here`] names it) or out.
    /// The server of that user decides; for one of another server, this one
    /// passes it on.
    pub(crate) fn services_login(
        &self,
        peer_sid: &str,
        sid: &str,
        uid: &str,
        account: Option<&str>,
    ) {
        if !self.owns_local_uid(uid) {
            let Some(user) = self.remote_user_by_uid(uid) else {
                return;
            };
            // Never back to where it came from.
            if !self.is_behind_link(peer_sid, &user.server_sid) {
                let msg = crate::s2s::LinkMessage::Ssu {
                    sid: sid.to_owned(),
                    uid: uid.to_owned(),
                    account: account.unwrap_or("*").to_owned(),
                };
                self.send_towards(&user.server_sid, msg.to_line());
            }
            return;
        }
        // The name has to say that it is one of these services.
        let named = account.is_none_or(|account| {
            account.rsplit_once('@').is_some_and(|(name, server)| {
                !name.is_empty()
                    && self
                        .services_of_link(peer_sid)
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(server))
            }) && !self.accounts.exists(&self.fold(account))
        });
        if !named || !self.trusts_services(peer_sid, sid) {
            tracing::warn!(event = "services.refused", %peer_sid, %sid, %uid, "a server that is not in `services` tried to change the login of a user");
            return;
        }
        let client = uid
            .strip_prefix(&self.info.sid)
            .and_then(|id| id.parse().ok())
            .and_then(|id: u64| self.by_id.get(&id).map(|c| c.clone()));
        if let Some(client) = client.filter(|c| c.data.lock().registered) {
            client.request_services_login(account.map(str::to_owned));
        }
    }

    /// The server routed through `peer_sid` that introduced `uid`, by name,
    /// if we do not know that user (any more).
    #[must_use]
    pub fn server_of_unknown_uid(&self, peer_sid: &str, uid: &str) -> Option<String> {
        let sid = uid.get(..3).filter(|sid| uid.len() > sid.len())?;
        if self.route_owner(sid).as_deref() != Some(peer_sid)
            || self.remote_user_by_uid(uid).is_some()
        {
            return None;
        }
        self.server_name_of_sid(sid)
    }

    /// Whether `peer_sid` may relay a message whose display `source` is a
    /// `nick!user@host`: the named nick must be a known remote user routed via
    /// this peer. Prevents a peer forging traffic as another server's users.
    #[must_use]
    pub fn remote_source_authorized(&self, peer_sid: &str, source: &str) -> bool {
        // A server may speak for itself: plugin-originated NOTICEs and PRIVMSGs
        // carry the originating server's name. Authorised exactly like one of
        // that server's users would be — the route must lead back to the peer
        // the frame arrived on.
        if self.server_source_sid(source).is_some() {
            return self.server_source_authorized(peer_sid, source);
        }
        let nick = source.split('!').next().unwrap_or(source);
        let folded = self.fold(nick);
        match self.remote_users.get(&folded) {
            Some(user) => self
                .remote_routes
                .get(&user.server_sid)
                .is_some_and(|owner| owner.as_str() == peer_sid),
            None => false,
        }
    }

    /// The SID a server-originated S2S source names, if `source` is one.
    ///
    /// A frame from a user always carries the full `nick!user@host` mask (see
    /// the `source_mask` every message path builds), so a bare name is the only
    /// thing that can stand for a server. Insisting on that matters: nothing
    /// requires a server name to contain a dot, so a nick and a server name can
    /// collide, and without the check the real user's traffic would be rejected
    /// as forged — while the server of that name could speak as the user.
    fn server_source_sid(&self, source: &str) -> Option<String> {
        if source.contains('!') {
            return None;
        }
        self.server_name_owner(source)
    }

    /// The SID of the server called `name`, this one included.
    #[must_use]
    pub fn sid_of_server_name(&self, name: &str) -> Option<String> {
        if name.eq_ignore_ascii_case(&self.info.name) {
            return Some(self.info.sid.clone());
        }
        self.server_source_sid(name)
    }

    /// The name of the server `sid`, if it is linked.
    #[must_use]
    pub fn server_name_of_sid(&self, sid: &str) -> Option<String> {
        if let Some(link) = self.links.get(sid) {
            return Some(link.name.clone());
        }
        self.remote_servers.get(sid).map(|s| s.name.clone())
    }

    /// Name and description of the server `sid`, as `WHOIS` shows them.
    #[must_use]
    pub fn server_label(&self, sid: &str) -> (String, String) {
        if let Some(link) = self.links.get(sid) {
            return (link.name.clone(), link.description.clone());
        }
        match self.remote_servers.get(sid) {
            Some(server) => (server.name.clone(), server.description.clone()),
            None => (sid.to_owned(), "remote server".to_owned()),
        }
    }

    /// Whether `source` names a linked server reachable through `peer_sid`.
    #[must_use]
    pub fn server_source_authorized(&self, peer_sid: &str, source: &str) -> bool {
        self.server_source_sid(source).is_some_and(|sid| {
            self.remote_routes
                .get(&sid)
                .is_some_and(|owner| owner.as_str() == peer_sid)
        })
    }

    /// Whether any peer links are up.
    #[must_use]
    pub fn has_links(&self) -> bool {
        !self.links.is_empty()
    }

    /// Register (or replace) a remote user learned over S2S.
    pub fn register_remote_user(&self, user: RemoteUser) {
        let folded = self.fold(&user.nick);
        self.remote_insert(folded, user);
    }

    /// Insert or refresh a remote user at `folded`, keeping the uid→folded index
    /// consistent (and dropping the index entry of any different user this
    /// replaces at the same nick).
    fn remote_insert(&self, folded: String, user: RemoteUser) {
        let stale_uid = self
            .remote_users
            .get(&folded)
            .and_then(|prev| (prev.uid != user.uid).then(|| prev.clone()));
        if let Some(prev) = stale_uid {
            self.keep_batch_sender(&prev);
            let old = prev.uid;
            self.remote_by_uid.remove(&old);
            self.remote_epochs.remove(&old);
        }
        let mut user = user;
        user.epoch = self
            .remote_epochs
            .entry(user.uid.clone())
            .or_insert_with(boot_id)
            .clone();
        let (uid, bot) = (user.uid.clone(), user.bot);
        // The index last: it never names a key that nobody is under yet.
        self.remote_users.insert(folded.clone(), user);
        self.remote_by_uid.insert(uid, folded);
        self.touch_bots_if(bot);
    }

    /// A bot came, went, or is somewhere else now, if it is one.
    fn touch_bots_if(&self, bot: bool) {
        if bot {
            self.bot_lists.touch();
        }
    }

    /// Every user of a linked server with the umode `+B`, with its channels.
    pub(crate) fn remote_bots<T>(
        &self,
        read: impl Fn(&RemoteUser, HashSet<String>) -> T,
    ) -> Vec<T> {
        let bots: Vec<RemoteUser> = self
            .remote_users
            .iter()
            .filter(|u| u.bot)
            .map(|u| u.clone())
            .collect();
        bots.iter()
            .map(|bot| {
                let channels = self.remote_channels.get(&bot.uid);
                read(bot, channels.map(|c| c.clone()).unwrap_or_default())
            })
            .collect()
    }

    /// This server's operators of a channel.
    pub(crate) fn channel_operators(&self, folded: &str) -> Vec<Arc<ClientEntry>> {
        self.find_channel(folded)
            .map(|channel| channel.member_snapshot())
            .unwrap_or_default()
            .into_iter()
            .filter(|(_, prefix)| prefix.op)
            .map(|(entry, _)| entry)
            .collect()
    }

    /// Remove a remote user by UID via the index. Returns the removed record.
    fn remote_remove_by_uid(&self, uid: &str) -> Option<RemoteUser> {
        self.remote_epochs.remove(uid);
        let folded = self.remote_by_uid.get(uid).map(|f| f.clone())?;
        // Kept while nobody can change or look up the user, and before
        // anybody can find them gone (see [`Self::settle_remote_sender`]).
        let removed = self.remote_users.remove_if(&folded, |_, user| {
            self.keep_batch_sender(user);
            true
        });
        self.remote_by_uid.remove(uid);
        let (_, user) = removed?;
        self.touch_bots_if(user.bot);
        Some(user)
    }

    /// `user` leaves: the multiline messages they began and that are still
    /// being collected are from them as they were last. (The lock of the open
    /// messages is taken last, so this may hold one of the registry.)
    fn keep_batch_sender(&self, user: &RemoteUser) {
        for batch in self.remote_batches.lock().values_mut() {
            if let Some(sender) = &mut batch.sender
                && sender.uid == user.uid
                && sender.epoch == user.epoch
            {
                *sender = user.clone();
            }
        }
    }

    /// Accept a remote user introduction, resolving any nick collision by a
    /// deterministic rule (the lexicographically smaller UID wins — no synced
    /// clock needed). Returns a `KILL` to send back to the peer if the incoming
    /// user loses and must be removed at its origin.
    #[must_use]
    pub fn accept_remote_user(&self, user: RemoteUser) -> Option<crate::s2s::LinkMessage> {
        let folded = self.fold(&user.nick);
        let kill_for = |uid: String| crate::s2s::LinkMessage::Kill {
            uid,
            reason: "Nick collision".to_owned(),
        };

        if let Some(local) = self.find_client(&folded) {
            if user.uid < self.local_uid(local.id) {
                self.kill_local(&local, "Nick collision"); // incoming wins
                let mask = user.hostmask();
                self.remote_insert(folded, user);
                self.monitor_online_mask(&mask);
                None
            } else {
                Some(kill_for(user.uid)) // local wins; reject incoming
            }
        } else if let Some(existing) = self.remote_users.get(&folded).map(|r| r.clone()) {
            if existing.uid == user.uid {
                self.remote_insert(folded, user); // re-introduction; refresh
                None
            } else if user.uid < existing.uid {
                self.drop_collided(&existing);
                let mask = user.hostmask();
                self.remote_insert(folded, user);
                self.monitor_online_mask(&mask);
                None
            } else {
                Some(kill_for(user.uid))
            }
        } else {
            // A user appearing anywhere on the network is "online" to a
            // MONITOR watcher here — presence is network-wide, not per-server.
            let mask = user.hostmask();
            self.remote_insert(folded, user);
            self.monitor_online_mask(&mask);
            None
        }
    }

    /// Remove a remote user who lost a nick collision here, and tell every
    /// link: the one towards its server, which disconnects it, and the others
    /// too. Those may see no collision (the winner has another nick again by
    /// then) and would keep the user for ever: its `QUIT` does not get past
    /// this server, which does not know the user any more.
    fn drop_collided(&self, loser: &RemoteUser) {
        let kill = crate::s2s::LinkMessage::Kill {
            uid: loser.uid.clone(),
            reason: "Nick collision".to_owned(),
        };
        self.propagate_to_links(&kill.to_line());
        self.purge_remote_memberships(&loser.uid, "Nick collision");
        self.remote_remove_by_uid(&loser.uid);
    }

    /// The user `uid` goes with `remove`, because of a line from the peer that
    /// `sid` is linked through: tell that peer what the channels they were in
    /// are like. If it knew of the collision before it read our burst, it has
    /// ignored what that said about a channel nobody else of ours was in (see
    /// [`Self::burst_channel_is_gone`]). Here the collision only came after
    /// its burst, with which the channel has been merged by then, so it lives
    /// on as it was. Nothing is said once the peer has confirmed our burst.
    pub fn restating_channels_of<R>(&self, uid: &str, sid: &str, remove: impl FnOnce() -> R) -> R {
        let peer = self
            .route_for(sid)
            .and_then(|peer| self.links.get(&peer).map(|link| link.clone()))
            .filter(|link| !link.ts6 && !link.unseen.lock().has_seen_burst());
        let channels: Vec<String> = match self.client_by_uid(uid) {
            Some(client) => client.data.lock().channels.iter().cloned().collect(),
            None => match (self.remote_channels.get(uid), self.remote_user_by_uid(uid)) {
                (Some(channels), Some(user))
                    if self.route_for(&user.server_sid) != self.route_for(sid) =>
                {
                    channels.iter().cloned().collect()
                }
                _ => Vec::new(),
            },
        };
        let result = remove();
        for channel in channels.iter().filter_map(|name| self.find_channel(name)) {
            let Some(link) = &peer else { break };
            let state = {
                let d = channel.data.lock();
                // A user of another server's only goes when that says so.
                let others = d.members.len()
                    + d.remote_members
                        .keys()
                        .filter(|&member| member != uid)
                        .count();
                if others == 0 || d.name.starts_with('&') {
                    continue;
                }
                channel_state(&d)
            };
            for msg in state {
                link.send(msg.to_line());
            }
        }
        result
    }

    /// Announce a local user's nick change to all peers (S2S).
    pub fn propagate_nick_change(&self, client_id: u64, new_nick: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Nick {
            uid: self.local_uid(client_id),
            nick: new_nick.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Apply a remote user's nick change: re-key the registry, update channel
    /// memberships, and announce it to local members who share a channel.
    ///
    /// A nick change can collide with an existing holder just like an
    /// introduction; it is resolved by the same deterministic rule (smaller UID
    /// wins). Returns whether the user still exists, so that the change is to
    /// be passed on: `false` if it lost (see [`Self::drop_collided`]).
    #[must_use]
    pub fn remote_nick_change(&self, uid: &str, new_nick: &str) -> bool {
        let Some(old) = self.remote_user_by_uid(uid) else {
            return false;
        };
        if old.nick == new_nick {
            return true;
        }
        let (old_folded, new_folded) = (self.fold(&old.nick), self.fold(new_nick));

        // Collision handling (unless this is a pure case change of the same nick).
        if new_folded != old_folded {
            if let Some(local) = self.find_client(&new_folded) {
                if uid < self.local_uid(local.id).as_str() {
                    let loser = self.local_uid(local.id);
                    self.restating_channels_of(&loser, &old.server_sid, || {
                        self.kill_local(&local, "Nick collision"); // changer wins
                    });
                } else {
                    self.drop_collided(&old); // incumbent wins
                    return false;
                }
            } else if let Some(existing) = self.remote_users.get(&new_folded).map(|r| r.clone()) {
                if uid < existing.uid.as_str() {
                    self.restating_channels_of(&existing.uid, &old.server_sid, || {
                        self.drop_collided(&existing);
                    });
                } else {
                    self.drop_collided(&old);
                    return false;
                }
            }
        }

        let mut updated = old.clone();
        updated.nick = new_nick.to_owned();
        // Same uid, new nick key: `remote_insert` re-points the uid index.
        // The old key goes after that, so that they never seem to be gone.
        self.remote_insert(new_folded.clone(), updated);
        if new_folded != old_folded {
            self.remote_users.remove(&old_folded);
        }
        self.retarget_remote_batches(&old_folded, new_nick);
        // 1:1 calls with this user match its frames by nick.
        let key = crate::calls::party_key(self, old.account.as_deref(), new_nick);
        self.calls
            .rename_remote_direct(uid, &old_folded, &new_folded, &key);

        let line = self.remote_user_event(
            &old,
            Line::user(&old.nick, &old.user, &old.host)
                .command("NICK")
                .param(new_nick)
                .body(),
        );
        let mut notified: HashSet<u64> = HashSet::new();
        for channel in self.remote_membership_channels(uid) {
            let is_member = {
                let mut d = channel.data.lock();
                match d.remote_members.get_mut(uid) {
                    Some(member) => {
                        member.nick = new_nick.to_owned();
                        true
                    }
                    None => false,
                }
            };
            if is_member {
                for (entry, _) in channel.member_snapshot() {
                    if notified.insert(entry.id) {
                        crate::deliver::to_client(&entry, &line);
                    }
                }
                // draft/event-playback: the nick change appears in each
                // channel's history.
                let (folded, display) = {
                    let d = channel.data.lock();
                    (self.fold(&d.name), d.name.clone())
                };
                self.record_channel_event(
                    &folded,
                    &display,
                    &old.hostmask(),
                    crate::history::MessageKind::Nick,
                    new_nick.to_owned(),
                );
            }
        }
        // WHOWAS: the old remote identity is now history. MONITOR sees the old
        // nick go offline and the new one come online, exactly as for a local
        // nick change.
        self.record_whowas(&old.nick, &old.user, &old.host, &old.realname);
        self.monitor_offline(&old.nick);
        self.monitor_online(new_nick, &format!("{new_nick}!{}@{}", old.user, old.host));
        true
    }

    /// Drop `folded` from a remote user's channel-membership index (after the
    /// member entry itself was removed from the channel).
    pub fn remote_channel_removed(&self, uid: &str, folded: &str) {
        if let Some(mut set) = self.remote_channels.get_mut(uid) {
            set.remove(folded);
        }
    }

    /// The channels a remote user is currently a member of (via the
    /// `remote_channels` index — O(channels-of-user)).
    fn remote_membership_channels(&self, uid: &str) -> Vec<Arc<ChannelEntry>> {
        let Some(folded) = self.remote_channels.get(uid).map(|s| s.clone()) else {
            return Vec::new();
        };
        folded
            .iter()
            .filter_map(|name| self.find_channel(name))
            .collect()
    }

    /// Remove a remote user from every channel it is in, announcing a QUIT to
    /// each local member who shared one (deduped). Used by quits, netsplits and
    /// collision kills.
    fn purge_remote_memberships(&self, uid: &str, reason: &str) {
        let Some((_, folded_set)) = self.remote_channels.remove(uid) else {
            return;
        };
        let user = self.remote_user_by_uid(uid);
        let quit = user.as_ref().map(|user| {
            self.remote_user_event(
                user,
                Line::user(&user.nick, &user.user, &user.host)
                    .command("QUIT")
                    .trailing(reason)
                    .body(),
            )
        });
        // A netsplit's QUITs travel in its `netsplit` batch.
        let net_batch = crate::deliver::current_net_batch();
        let mut notified: HashSet<u64> = HashSet::new();
        for folded in folded_set {
            let Some(channel) = self.find_channel(&folded) else {
                continue;
            };
            let (removed, display) = {
                let mut d = channel.data.lock();
                (d.remote_members.remove(uid).is_some(), d.name.clone())
            };
            if removed {
                if let Some(quit) = &quit {
                    for (entry, _) in channel.member_snapshot() {
                        if notified.insert(entry.id) {
                            match &net_batch {
                                Some(batch) => batch.deliver(&entry, quit),
                                None => crate::deliver::to_client(&entry, quit),
                            }
                        }
                    }
                }
                // draft/event-playback: the quit appears in each channel's
                // history (netsplits included).
                if let Some(user) = &user {
                    self.record_channel_event(
                        &folded,
                        &display,
                        &user.hostmask(),
                        crate::history::MessageKind::Quit,
                        reason.to_owned(),
                    );
                }
                self.reap_channel(&folded);
            }
        }
    }

    /// Whether `uid` is in this server's own UID namespace (`<our-sid><id>`).
    #[must_use]
    pub fn owns_local_uid(&self, uid: &str) -> bool {
        uid.strip_prefix(&self.info.sid)
            .and_then(|rest| rest.parse::<u64>().ok())
            .is_some()
    }

    /// Disconnect a local client a link message removes, and take it off the
    /// server at once rather than when its connection notices. The next lines
    /// of the link depend on it: a channel that only this client was in is
    /// gone for the peer, and what the peer says of it next is about a new
    /// one.
    fn kill_local(&self, client: &Arc<ClientEntry>, reason: &str) {
        client.request_kill(reason);
        // One that is still registering is in no channel, and its own
        // connection may be introducing it right now.
        if client.data.lock().registered {
            self.teardown_user(client, reason);
        }
    }

    /// Handle an inbound `KILL` for `uid`: disconnect the local client if the UID
    /// is ours, otherwise drop the remote user.
    pub fn kill_by_uid(&self, uid: &str, reason: &str) {
        if let Some(id) = uid
            .strip_prefix(&self.info.sid)
            .and_then(|rest| rest.parse::<u64>().ok())
        {
            if let Some(client) = self.by_id.get(&id).map(|c| c.clone()) {
                self.kill_local(&client, reason);
            }
        } else {
            self.remote_quit(uid, reason);
        }
    }

    /// Route an oper-initiated KILL of a remote user towards its owning
    /// server. The owner disconnects the client, whose QUIT then propagates
    /// back through the tree and purges every server's bookkeeping.
    pub fn kill_remote(&self, user: &RemoteUser, reason: &str) {
        let line = crate::s2s::LinkMessage::Kill {
            uid: user.uid.clone(),
            reason: reason.to_owned(),
        }
        .to_line();
        self.send_towards(&user.server_sid, line);
    }

    /// Handle a remote user quitting: purge them from the registry and from
    /// every channel (announcing a QUIT to local members, deduped).
    pub fn remote_quit(&self, uid: &str, reason: &str) {
        // WHOWAS and MONITOR treat the network as one presence space: a remote
        // user leaving it is exactly as observable as a local one.
        let departed = self.remote_user_by_uid(uid);
        crate::calls::remote_user_gone(self, uid, reason == "*.net *.split");
        self.purge_remote_memberships(uid, reason);
        self.remote_remove_by_uid(uid);
        if let Some(user) = departed {
            self.record_whowas(&user.nick, &user.user, &user.host, &user.realname);
            self.monitor_offline(&user.nick);
        }
    }

    /// The identity a direct-message conversation is filed under for the
    /// user `nick`: its account (`a:<folded>`) when logged in, else the
    /// guest's network-wide UID (`g:<uid>`), which no later connection can
    /// take over. A guest's conversations therefore end with its session:
    /// whoever picks up the nick next (a guest or an account) never sees them.
    /// Names that are not users (the server itself) stay their folded name.
    #[must_use]
    pub fn dm_identity(&self, nick: &str) -> String {
        let folded = self.fold(nick);
        if let Some(client) = self.find_client(&folded) {
            return self.client_dm_identity(&client);
        }
        if let Some(user) = self.find_remote_user(&folded) {
            return self.remote_dm_identity(&user);
        }
        folded
    }

    /// [`Server::dm_identity`] of a remote user found already (not looked
    /// up by its nick again).
    #[must_use]
    pub fn remote_dm_identity(&self, user: &RemoteUser) -> String {
        match &user.account {
            Some(account) => format!("a:{}", self.fold(account)),
            // Remote uids restart with their server: the epoch keeps this
            // guest's conversations from the next one's.
            // The epoch of the record found (not looked up by its uid
            // again: that may be another user's by now).
            None if user.epoch.is_empty() => format!("g:{}", user.uid),
            None => format!("g:{}.{}", user.uid, user.epoch),
        }
    }

    /// [`Server::dm_identity`] of the local user `client`, whatever nick it
    /// (or anyone else) holds now.
    #[must_use]
    pub fn client_dm_identity(&self, client: &ClientEntry) -> String {
        let account = client.data.lock().account.clone();
        match account {
            Some(account) => format!("a:{}", self.fold(&account)),
            // Client ids restart at 1 with the process, so the UID alone
            // would hand a persisted guest conversation to whoever gets the
            // same id after a restart: the run's id makes it unique.
            None => format!("g:{}.{}", self.local_uid(client.id), self.boot_id),
        }
    }

    /// [`Server::dm_identity`] for a history *query* about `nick`: an offline
    /// nick that names an account means that account's conversations.
    #[must_use]
    pub fn dm_identity_lookup(&self, nick: &str) -> String {
        let folded = self.fold(nick);
        if self.find_client(&folded).is_some() || self.find_remote_user(&folded).is_some() {
            return self.dm_identity(nick);
        }
        if self.accounts.exists(nick) {
            return format!("a:{folded}");
        }
        folded
    }

    /// The history key of the direct-message conversation between the users
    /// `a` and `b` as they are now (see [`Server::dm_identity`]).
    #[must_use]
    pub fn dm_key(&self, a: &str, b: &str) -> String {
        crate::history::pair_key(&self.dm_identity(a), &self.dm_identity(b))
    }

    /// [`Server::dm_key`] of the conversation between the user `a` and the
    /// remote user `b` found already: `b` as it was found, whoever has its
    /// nick by now.
    #[must_use]
    pub fn dm_key_with_remote(&self, a: &str, b: &RemoteUser) -> String {
        crate::history::pair_key(&self.dm_identity(a), &self.remote_dm_identity(b))
    }

    /// Display name for a party of a direct-message key: the current nick of
    /// a user logged in to that account, else the account's name, else the
    /// folded nick itself.
    #[must_use]
    pub fn dm_party_display(&self, party: &str) -> String {
        if let Some(guest) = party.strip_prefix("g:") {
            // `g:<uid>.<run>` is a guest of this server (of this run only),
            // `g:<uid>` a guest of another server.
            return match guest.split_once('.') {
                // `g:<uid>.<epoch>` a guest of another server, while it
                // is still the same user.
                Some((uid, run)) => {
                    let local = (run == self.boot_id)
                        .then(|| self.client_by_uid(uid).map(|c| c.nick()))
                        .flatten();
                    local
                        .or_else(|| {
                            self.remote_epochs
                                .get(uid)
                                .is_some_and(|e| e.as_str() == run)
                                .then(|| self.remote_user_by_uid(uid).map(|u| u.nick))
                                .flatten()
                        })
                        .unwrap_or_else(|| uid.to_owned())
                }
                None => self
                    .remote_user_by_uid(guest)
                    .map(|u| u.nick)
                    .unwrap_or_else(|| guest.to_owned()),
            };
        }
        let Some(account) = party.strip_prefix("a:") else {
            return self
                .find_client(party)
                .map(|c| c.nick())
                .or_else(|| self.find_remote_user(party).map(|u| u.nick))
                .unwrap_or_else(|| party.to_owned());
        };
        self.clients_snapshot()
            .into_iter()
            .find(|c| {
                c.data
                    .lock()
                    .account
                    .as_deref()
                    .is_some_and(|a| self.fold(a) == account)
            })
            .map(|c| c.nick())
            .or_else(|| self.accounts.info(account).map(|i| i.display))
            .unwrap_or_else(|| account.to_owned())
    }

    /// Look up a remote user by (folded) nickname.
    #[must_use]
    pub fn find_remote_user(&self, folded_nick: &str) -> Option<RemoteUser> {
        self.remote_users.get(folded_nick).map(|r| r.clone())
    }

    /// Send bytes to a specific peer link. Returns `false` if not linked.
    pub fn send_to_link(&self, sid: &str, bytes: Bytes) -> bool {
        match self.links.get(sid) {
            Some(link) => {
                link.send(bytes);
                true
            }
            None => false,
        }
    }

    /// The directly-connected link through which `sid` is reachable: the link
    /// itself, or (multi-hop) the peer that routes it. Returns the peer's SID.
    #[must_use]
    pub fn route_for(&self, sid: &str) -> Option<String> {
        if self.links.contains_key(sid) {
            return Some(sid.to_owned());
        }
        let owner = self.remote_routes.get(sid)?;
        self.links
            .contains_key(owner.value())
            .then(|| owner.clone())
    }

    /// Whether server `sid` is reached over a native ferrix link, which
    /// carries extensions such as call frames (a TS6 bridge does not).
    #[must_use]
    pub fn route_is_native(&self, sid: &str) -> bool {
        self.route_for(sid)
            .and_then(|peer| self.links.get(&peer).map(|l| !l.ts6))
            .unwrap_or(false)
    }

    /// Send bytes towards `sid`, following the route through an intermediate
    /// peer if the server is not directly linked. Returns `false` if unroutable.
    pub fn send_towards(&self, sid: &str, bytes: Bytes) -> bool {
        match self.route_for(sid) {
            Some(peer) => self.send_to_link(&peer, bytes),
            None => false,
        }
    }

    /// Broadcast bytes to every peer link.
    pub fn propagate_to_links(&self, bytes: &Bytes) {
        for link in self.links.iter() {
            link.send(bytes.clone());
        }
    }

    /// Forward bytes to every peer link except the one they arrived on. This is
    /// what makes multi-hop (tree) topologies work: state changes applied from
    /// one link are re-announced down every other link. Loop-free on a link
    /// tree (the configured topology); a cyclic mesh is not supported.
    /// Backpressure for a link's read loop: before applying (and forwarding)
    /// the next line from `origin_sid`, wait until every other link's send
    /// queue has room for what that line may fan out into (a line that
    /// fans out into more, a TS6 `SJOIN`, uses [`Self::forward_reserved`]).
    /// A peer's burst
    /// (a netjoin) is forwarded line by line to every other link; without
    /// this, a large one could fill a slower link's queue and close that
    /// healthy link. A link that does not drain within
    /// [`LINK_ROOM_WAIT`] is stalled: the reader goes on, and that link
    /// closes once its queue is full.
    pub async fn room_on_other_links(&self, origin_sid: &str) {
        self.room_on_other_links_for(origin_sid, LINK_ROOM_LINES)
            .await;
    }

    /// [`Self::room_on_other_links`] for an inbound frame that fans out into
    /// up to `lines` lines (the end of a relayed multiline message).
    pub async fn room_on_other_links_for(&self, origin_sid: &str, lines: usize) {
        let others: Vec<LinkHandle> = self
            .links
            .iter()
            .filter(|l| l.sid != origin_sid && l.tx.capacity() < lines)
            .map(|l| l.clone())
            .collect();
        for link in others {
            if tokio::time::timeout(LINK_ROOM_WAIT, link.room_for(lines))
                .await
                .is_err()
            {
                tracing::warn!(event = "link.backpressure_timeout", peer = %link.name, "a link is not draining its send queue");
            }
        }
    }

    /// Apply one inbound frame that fans out into a block of up to
    /// `max_lines` lines, and forward that block to every link but
    /// `origin_sid`. Room for the whole block is held on every link first,
    /// on all of them at once (see [`hold_on_all`]); only then does `apply` change our state
    /// and return the lines, which are queued at once. Nothing waits
    /// between the change and its relay, so a later line about the same
    /// state (a `KICK` of a member the block adds) cannot overtake the
    /// block on a link that was slow to make room.
    pub async fn forward_reserved(
        &self,
        origin_sid: &str,
        max_lines: usize,
        apply: impl FnOnce() -> Vec<Bytes>,
    ) {
        let others: Vec<LinkHandle> = self
            .links
            .iter()
            .filter(|l| l.sid != origin_sid)
            .map(|l| l.clone())
            .collect();
        let held = hold_on_all(&others, max_lines).await;
        // Slots hold room, not a place in the queue: the change and its
        // relay go in one ordered step, or a `KICK` another reader applies
        // and relays meanwhile could still be queued first.
        self.relay_ordered(|| {
            let lines = apply();
            for (link, held) in others.iter().zip(held) {
                link.fill(held, &lines);
            }
            // A link registered while we waited took its burst before
            // `apply`, so the burst lacks the change: it gets the block
            // too. One registered from here on bursts after `apply`.
            for link in self.links.iter() {
                if link.sid != origin_sid && !others.iter().any(|o| o.sid == link.sid) {
                    link.fill(None, &lines);
                }
            }
        });
    }

    /// Apply a change and queue its relay as one step with respect to other
    /// such steps: a membership change and a later change to the same
    /// member (an `SJOIN` from one link, a `KICK` from another) then reach
    /// every link in the order they were applied here. Only for
    /// synchronous work that does not wait; nothing that holds a
    /// channel's lock may call it.
    pub fn relay_ordered<R>(&self, f: impl FnOnce() -> R) -> R {
        let _order = self.relay_order();
        f()
    }

    /// [`Self::relay_ordered`] for a step that lasts as long as the guard.
    pub fn relay_order(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.relay_order.try_lock().unwrap_or_else(|| {
            #[cfg(test)]
            self.relay_waits.fetch_add(1, Ordering::SeqCst);
            self.relay_order.lock()
        })
    }

    /// The topic or mode `changes` of peer `sid` have been applied (`merged`:
    /// from a burst). If one crossed a change of ours on the link, the two
    /// servers have each other's now. One of them tells the other what it has
    /// (see [`Self::settler_is_behind`]). Call in the ordered step that applied
    /// the change, or one made here meanwhile is missed (see [`Self::relay_ordered`]).
    pub fn settle_crossed(
        &self,
        sid: &str,
        channel_name: &str,
        changes: Vec<crate::crossing::Change>,
        merged: bool,
    ) {
        use crate::crossing::Setting;
        use crate::s2s::LinkMessage;
        let Some(link) = self.links.get(sid).map(|l| l.clone()) else {
            return;
        };
        if link.ts6 || self.settler_is_behind(sid) {
            return;
        }
        let folded = self.fold(channel_name);
        let crossed = link
            .unseen
            .lock()
            .crossed(|name| self.fold(name) == folded, changes, merged);
        if crossed.is_empty() {
            return;
        }
        let Some(channel) = self.find_channel(&folded) else {
            return;
        };
        let source = self.info.name.clone();
        let mut accum = ModeAccum::default();
        let mut args = Vec::new();
        let mut topic = None;
        let (name, ts) = {
            let d = channel.data.lock();
            for setting in crossed {
                match setting {
                    Setting::Topic => {
                        let ours = d.topic.as_ref();
                        topic = Some(LinkMessage::Stopic {
                            ts: d.created_at,
                            channel: d.name.clone(),
                            source: source.clone(),
                            set_by: ours.map_or_else(|| source.clone(), |t| t.set_by.clone()),
                            set_at: ours.map_or_else(now_unix, |t| t.set_at),
                            text: ours.map(|t| t.text.clone()).unwrap_or_default(),
                        });
                    }
                    Setting::Mode('k') => {
                        accum.push(d.modes.key.is_some(), 'k');
                        args.extend(d.modes.key.clone());
                    }
                    Setting::Mode('l') => {
                        accum.push(d.modes.limit.is_some(), 'l');
                        args.extend(d.modes.limit.map(|l| l.to_string()));
                    }
                    Setting::Mode(c) => {
                        if let Some(mode) = BOOL_MODES.iter().find(|m| m.letter == c) {
                            accum.push((mode.get)(&d.modes), c);
                        }
                    }
                    Setting::Entry(c @ ('o' | 'v'), uid) => {
                        let prefix = match self.local_id_of_uid(&uid) {
                            Some(id) => d.members.get(&id).map(|m| m.prefix),
                            None => d.remote_members.get(&uid).map(|m| m.prefix),
                        };
                        if let Some(prefix) = prefix {
                            accum.push(if c == 'o' { prefix.op } else { prefix.voice }, c);
                            args.push(uid);
                        }
                    }
                    Setting::Entry(c, mask) => {
                        let list = match c {
                            'b' => &d.bans,
                            'e' => &d.exceptions,
                            _ => &d.invex,
                        };
                        let ours = list.iter().find(|b| b.mask.eq_ignore_ascii_case(&mask));
                        accum.push(ours.is_some(), c);
                        args.push(ours.map_or(mask, |b| b.mask.clone()));
                    }
                }
            }
            (d.name.clone(), d.created_at)
        };
        if let Some(topic) = topic {
            link.send(topic.to_line());
        }
        if !accum.is_empty() {
            let msg = LinkMessage::Smode {
                channel: name,
                source,
                ts,
                flags: accum.flags,
                args,
            };
            link.send(msg.to_line());
        }
    }

    /// Whether crossed changes on the link to peer `sid` are settled by the
    /// peer: the server of the whole network with the smallest SID is on its
    /// side. So what is settled only ever travels away from that server. If
    /// each link had a side of its own, two servers linked through a third
    /// could go on correcting each other through it for ever.
    fn settler_is_behind(&self, sid: &str) -> bool {
        let smallest = self
            .links
            .iter()
            .map(|link| link.sid.clone())
            .chain(self.remote_servers.iter().map(|server| server.sid.clone()))
            .min();
        smallest.is_some_and(|smallest| {
            smallest < self.info.sid && self.route_owner(&smallest).as_deref() == Some(sid)
        })
    }

    /// Peer `sid` answered a `PING`.
    pub fn link_answered(&self, sid: &str, token: &str) {
        if let Some(link) = self.links.get(sid).map(|l| l.clone()) {
            link.answered(&self.info.sid, token);
        }
    }

    pub fn forward_to_links(&self, origin_sid: &str, bytes: &Bytes) {
        for link in self.links.iter() {
            if link.sid != origin_sid {
                link.send(bytes.clone());
            }
        }
    }

    /// Send our full view of the network to a freshly-linked peer (burst):
    /// the topology (every other server we know), every user we know — local,
    /// and (multi-hop) remote users we route — with away state, then every
    /// channel's memberships (with prefixes), topic, modes, and
    /// ban/exception/invite lists.
    pub fn burst_to_peer(&self, sid: &str) {
        let Some(link) = self.links.get(sid).map(|l| l.clone()) else {
            return;
        };
        for line in self.burst_lines(sid) {
            link.send(line);
        }
    }

    /// Our complete state for new peer `sid`, as the lines of its burst. A
    /// link's writer sends these before anything queued for the peer: the
    /// queue is bounded and drops what does not fit, which a burst (every
    /// user, channel and call ban decision) must never lose.
    #[must_use]
    pub fn burst_lines(&self, sid: &str) -> Vec<Bytes> {
        use crate::s2s::LinkMessage;
        let Some(handle) = self.links.get(sid).map(|l| l.clone()) else {
            return Vec::new();
        };
        let link = BurstBuf {
            handle: &handle,
            lines: std::cell::RefCell::new(Vec::new()),
        };

        // 0. Topology: every other server we know, parents before children so
        //    each `uplink` (and each user's SID below) is already introduced.
        //    This is what lets the peer refuse a later loop-closing link.
        let mut announced: HashSet<String> = HashSet::from([self.info.sid.clone()]);
        let mut queue: Vec<LinkMessage> = Vec::new();
        for other in self.links.iter() {
            if other.sid == sid {
                continue;
            }
            announced.insert(other.sid.clone());
            queue.push(LinkMessage::Sserver {
                name: other.name.clone(),
                sid: other.sid.clone(),
                uplink: self.info.sid.clone(),
                description: other.description.clone(),
            });
        }
        let mut pending = self.remote_servers_snapshot();
        pending.retain(|s| s.sid != sid);
        while !pending.is_empty() {
            let ready: Vec<RemoteServer> = {
                let (ready, rest): (Vec<_>, Vec<_>) = pending
                    .into_iter()
                    .partition(|s| announced.contains(&s.uplink));
                pending = rest;
                ready
            };
            if ready.is_empty() {
                // Orphaned uplinks (shouldn't happen on a consistent tree):
                // announce them anyway rather than dropping them silently.
                for s in pending.drain(..) {
                    queue.push(LinkMessage::Sserver {
                        name: s.name,
                        sid: s.sid,
                        uplink: s.uplink,
                        description: s.description,
                    });
                }
                break;
            }
            for s in ready {
                announced.insert(s.sid.clone());
                queue.push(LinkMessage::Sserver {
                    name: s.name,
                    sid: s.sid,
                    uplink: s.uplink,
                    description: s.description,
                });
            }
        }
        for msg in queue {
            link.send(msg.to_line());
        }

        // 1. Local users (+ away state). Services are announced separately
        //    (they are not users) once the topology above is in place.
        for entry in self.clients.iter() {
            let uid = self.local_uid(entry.id);
            let d = entry.data.lock();
            if !d.registered || d.service {
                continue;
            }
            link.send(
                LinkMessage::Uid {
                    sid: self.info.sid.clone(),
                    uid: uid.clone(),
                    lamport: 0,
                    nick: d.nick.clone(),
                    user: d.user.clone(),
                    host: d.host.clone(),
                    account: d.account.clone().unwrap_or_else(|| "*".to_owned()),
                    realname: d.realname.clone(),
                }
                .to_line(),
            );
            if let Some(away) = &d.away {
                link.send(
                    LinkMessage::Saway {
                        uid: uid.clone(),
                        reason: Some(away.clone()),
                    }
                    .to_line(),
                );
            }
            if let Some(flags) = d.shared_umodes() {
                link.send(LinkMessage::Sumode { uid, flags }.to_line());
            }
        }

        // 1a. Self-managed accounts, so the peer can authenticate users who
        //     registered anywhere (it keeps whichever copy is newer).
        // Under the save lock: a change being stored (and maybe rolled
        // back) is not sent before it is settled.
        let records = {
            let _io = self.account_io.lock();
            self.accounts.managed_records()
        };
        for record in records {
            link.send(
                LinkMessage::AccountSync {
                    account: record.display.clone(),
                    updated_ms: record.updated_ms,
                    fields: record.encode_fields(),
                }
                .to_line(),
            );
        }

        // 1c. The E2EE key directory.
        for (account, device, record) in self.keys.snapshot() {
            if let Some(json) = record.synced_json() {
                link.send(
                    LinkMessage::KeySync {
                        account,
                        device,
                        updated_ms: record.updated_ms,
                        record: json,
                    }
                    .to_line(),
                );
            }
        }
        for (account, device, updated_ms) in self.keys.tombstones() {
            link.send(
                LinkMessage::KeySync {
                    account,
                    device,
                    updated_ms,
                    record: "*".to_owned(),
                }
                .to_line(),
            );
        }
        // Encryption handshakes nobody fetched yet: a server that was away
        // did not get those sent meanwhile.
        for (mail, waiting) in self.mailbox.newest(MAX_BURST_KEY_MAIL) {
            for line in key_mail_lines(&mail, &waiting) {
                link.send(line);
            }
        }

        // 1b. Network-wide services we know of (ours and those we route),
        //     except the peer's own.
        for svc in self.services.snapshot() {
            if svc.network_wide()
                && svc.sid != sid
                && self.route_for(&svc.sid).as_deref() != Some(sid)
            {
                link.send(
                    LinkMessage::Service {
                        sid: svc.sid,
                        name: svc.name,
                        kind: svc.kind,
                        info: svc.info,
                    }
                    .to_line(),
                );
            }
        }

        // 2. Remote users we route (multi-hop): this peer reaches them via us.
        for user in self.remote_users.iter() {
            if user.server_sid == sid {
                continue; // never announce a peer's own users back to it
            }
            link.send(
                LinkMessage::Uid {
                    sid: user.server_sid.clone(),
                    uid: user.uid.clone(),
                    lamport: 0,
                    nick: user.nick.clone(),
                    user: user.user.clone(),
                    host: user.host.clone(),
                    account: user.account.clone().unwrap_or_else(|| "*".to_owned()),
                    realname: user.realname.clone(),
                }
                .to_line(),
            );
            if let Some(away) = &user.away {
                link.send(
                    LinkMessage::Saway {
                        uid: user.uid.clone(),
                        reason: Some(away.clone()),
                    }
                    .to_line(),
                );
            }
            if let Some(flags) = user.umodes() {
                link.send(
                    LinkMessage::Sumode {
                        uid: user.uid.clone(),
                        flags,
                    }
                    .to_line(),
                );
            }
        }

        // 3. Channels: memberships (with prefixes), topic, modes, lists.
        //    Every channel frame carries the channel's creation timestamp so the
        //    peer can resolve a netjoin conflict in favour of the older channel.
        for channel in self.channels_snapshot() {
            let mut d = channel.data.lock();
            // The peer merges what it is told now as settings.
            d.untouched_defaults = false;
            let ts = d.created_at;
            for (id, member) in &d.members {
                link.send(
                    LinkMessage::Sjoin {
                        channel: d.name.clone(),
                        uid: self.local_uid(*id),
                        op: member.prefix.op,
                        voice: member.prefix.voice,
                        ts,
                    }
                    .to_line(),
                );
            }
            for (uid, member) in &d.remote_members {
                if member.server_sid == sid {
                    continue;
                }
                link.send(
                    LinkMessage::Sjoin {
                        channel: d.name.clone(),
                        uid: uid.clone(),
                        op: member.prefix.op,
                        voice: member.prefix.voice,
                        ts,
                    }
                    .to_line(),
                );
            }
            if let Some(topic) = &d.topic {
                link.send(
                    LinkMessage::Stopic {
                        ts,
                        channel: d.name.clone(),
                        source: "*".to_owned(),
                        set_by: topic.set_by.clone(),
                        set_at: topic.set_at,
                        text: topic.text.clone(),
                    }
                    .to_line(),
                );
            }
            let (mut flags, args) = d.modes.render(true);
            // A new channel starts `+nt` on the peer too, so a default that
            // was switched off here has to be named.
            flags.push_str(&cleared_default_modes(&d.name, &d.modes));
            if flags.len() > 1 {
                link.send(
                    LinkMessage::Smode {
                        channel: d.name.clone(),
                        source: "*".to_owned(),
                        ts,
                        flags,
                        args,
                    }
                    .to_line(),
                );
            }
            for line in list_lines(&d, ts) {
                link.send(line);
            }
            // Outstanding invitations, so a `+i` channel stays joinable for
            // someone invited before the link came up.
            for invited in d.invited.keys() {
                link.send(
                    LinkMessage::Sinvite {
                        source: "*".to_owned(),
                        target: invited.clone(),
                        channel: d.name.clone(),
                    }
                    .to_line(),
                );
            }
        }

        // 3a. Channel calls (after the memberships they depend on).
        for line in crate::calls::burst(self, sid) {
            link.send(line);
        }

        // 4. End of burst: the peer now has our complete state.
        link.send(
            LinkMessage::Ping {
                topic_ts: true,
                token: self.info.sid.clone(),
            }
            .to_line(),
        );
        link.lines.into_inner()
    }

    /// Announce a newly-registered local user to all peers.
    pub fn introduce_local(&self, entry: &ClientEntry) {
        if self.links.is_empty() {
            return;
        }
        let uid = self.local_uid(entry.id);
        let d = entry.data.lock();
        let msg = crate::s2s::LinkMessage::Uid {
            sid: self.info.sid.clone(),
            uid: uid.clone(),
            lamport: 0,
            nick: d.nick.clone(),
            user: d.user.clone(),
            host: d.host.clone(),
            account: d.account.clone().unwrap_or_else(|| "*".to_owned()),
            realname: d.realname.clone(),
        };
        let umodes = d.shared_umodes();
        drop(d);
        self.propagate_to_links(&msg.to_line());
        // Umodes travel separately (UID's shape is fixed), so a user that is
        // already an oper or invisible at introduction time stays so remotely.
        if let Some(flags) = umodes {
            self.propagate_to_links(&crate::s2s::LinkMessage::Sumode { uid, flags }.to_line());
        }
    }

    /// RFC 2811 nick delay for a user who left involuntarily: hold `nick`
    /// (reclaimable by `account`) for the configured delay, and — for a local
    /// departure — tell the network (`SNICKHOLD`). A no-op when disabled.
    pub fn hold_departed_nick(&self, nick: &str, account: Option<&str>, propagate: bool) {
        let Some(delay) = self.nicks.delay() else {
            return;
        };
        if nick.is_empty() || nick == "*" {
            return;
        }
        let folded = self.fold(nick);
        self.nicks
            .hold(&folded, account.map(|a| self.fold(a)), delay);
        if propagate && !self.links.is_empty() {
            let msg = crate::s2s::LinkMessage::NickHold {
                nick: nick.to_owned(),
                secs: delay.as_secs(),
                account: account.unwrap_or("*").to_owned(),
            };
            self.propagate_to_links(&msg.to_line());
        }
    }

    /// Apply a peer's `SNICKHOLD`, never for longer than our own delay (and
    /// not at all when the delay is disabled here).
    pub fn apply_remote_nick_hold(&self, nick: &str, secs: u64, account: Option<&str>) {
        let Some(delay) = self.nicks.delay() else {
            return;
        };
        let duration = delay.min(std::time::Duration::from_secs(secs));
        self.nicks
            .hold(&self.fold(nick), account.map(|a| self.fold(a)), duration);
    }

    /// Record a service announced by a peer (`SVC`). Returns `false` — and the
    /// frame is not forwarded — when the name is already in use network-wide.
    pub fn accept_remote_service(&self, sid: &str, name: &str, kind: &str, info: &str) -> bool {
        let folded = self.fold(name);
        if self.clients.contains_key(&folded) && self.services.find(&folded).is_none() {
            return false; // a local *user* holds the name
        }
        let server = self
            .links
            .get(sid)
            .map(|l| l.name.clone())
            .or_else(|| self.remote_servers.get(sid).map(|s| s.name.clone()))
            .unwrap_or_else(|| sid.to_owned());
        self.services.insert(
            folded,
            crate::service::ServiceInfo {
                name: name.to_owned(),
                sid: sid.to_owned(),
                server,
                distribution: "*".to_owned(),
                kind: kind.to_owned(),
                info: info.to_owned(),
                local_id: None,
            },
        )
    }

    /// Announce a departing local user to all peers. A departing *service*
    /// is withdrawn with `SVCQUIT` instead (it was never introduced as a user).
    pub fn withdraw_local(&self, client_id: u64, reason: &str) {
        if self.links.is_empty() {
            return;
        }
        let service_name = self.by_id.get(&client_id).and_then(|e| {
            let d = e.data.lock();
            d.service.then(|| d.nick.clone())
        });
        if let Some(name) = service_name {
            if self
                .services
                .find(&self.fold(&name))
                .is_some_and(|s| s.network_wide())
            {
                let msg = crate::s2s::LinkMessage::ServiceQuit { name };
                self.propagate_to_links(&msg.to_line());
            }
            return;
        }
        let msg = crate::s2s::LinkMessage::Quit {
            uid: self.local_uid(client_id),
            reason: reason.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Deliver a message relayed from a peer to a local recipient — or, if the
    /// target lives behind another link (multi-hop), forward it towards its
    /// server. Local delivery is routed through [`crate::deliver::Event`] so a
    /// recipient gets the `@time`/`@msgid`/`@account` tags it negotiated, and
    /// the DM is recorded for `chathistory` exactly like a local one.
    #[allow(clippy::too_many_arguments)]
    pub fn deliver_remote_message(
        &self,
        source: &str,
        target: &str,
        notice: bool,
        msgid: Option<String>,
        time_ms: Option<u64>,
        tags: Option<String>,
        text: &str,
    ) {
        let folded_target = self.fold(target);
        let source_nick = source.split('!').next().unwrap_or(source);
        let sealed = tags.as_deref().and_then(crate::e2ee::sealed_value);
        if let Some(client) = self.find_client(&folded_target) {
            let target_nick = client.nick();
            if self.refuse_remote_guest(source, self.remote_source_user(source), &client)
                || (sealed.is_none() && self.refuse_remote_plaintext(source, &target_nick, notice))
            {
                return;
            }
            let Some(text) = self.relayed_private_policy(source, &target_nick, notice, text) else {
                return;
            };
            let text = sealed.map_or(text.as_str(), |_| crate::e2ee::FALLBACK_TEXT);
            let (account, bot, oper, sender) = self.remote_source_meta(source);
            let push_account = account.clone();
            // Keep the origin's msgid/time when the wire carried them, so the
            // message is identical on every server (cross-server msgid refs).
            let msgid = msgid.unwrap_or_else(|| self.history.next_msgid());
            let now_ms = time_ms.unwrap_or_else(now_millis);
            // The recipient's SILENCE list applies to remote senders too: what
            // it withholds is not in the recipient's history either (the
            // sender's own server keeps the sender's copy).
            if client.silences(source, self.info.casemapping) {
                return;
            }
            // The conversation of the user it is delivered to, not of
            // whoever holds its nick once the plugins ran.
            let key = crate::history::pair_key(
                &self.dm_identity(source_nick),
                &self.client_dm_identity(&client),
            );
            self.history.record(
                &key,
                Arc::new(crate::history::StoredMessage {
                    withheld_from: None,
                    tags: crate::history::kept_tags(tags.as_deref()),
                    bot,
                    msgid: msgid.clone(),
                    time_ms: now_ms,
                    source: source.to_owned(),
                    account: account.clone(),
                    kind: if notice {
                        crate::history::MessageKind::Notice
                    } else {
                        crate::history::MessageKind::PrivMsg
                    },
                    target: target_nick.clone(),
                    text: crate::e2ee::stored_text(text, sealed),
                }),
            );
            let command = if notice { "NOTICE" } else { "PRIVMSG" };
            let body = format!(":{source} {command} {target_nick} :{text}");
            let mut event = crate::deliver::Event::new(body)
                .with_time(format_server_time(now_ms))
                .with_account(account)
                .with_sender(sender)
                .with_msgid(msgid)
                .with_bot(bot)
                .with_oper(oper);
            if let Some(tags) = tags {
                event = event.with_client_tags(tags);
            }
            crate::deliver::to_client(&client, &event);
            if !notice && crate::webpush::pushable(text) {
                self.push_to(&client, &event, push_account.as_deref());
            }
        } else if let Some(remote) = self.find_remote_user(&folded_target) {
            // Multi-hop: pass the message on towards the target's server,
            // keeping the origin msgid/time/tags intact.
            let msg = crate::s2s::LinkMessage::UserMessage {
                source: source.to_owned(),
                target: remote.nick.clone(),
                notice,
                msgid,
                time_ms,
                tags,
                text: text.to_owned(),
            };
            self.send_towards(&remote.server_sid, msg.to_line());
        }
    }

    /// Whether only end-to-end encrypted messages may go to `channel`: its
    /// mode `+E`, or the policy of this server.
    #[must_use]
    pub fn channel_requires_encryption(&self, channel: &ChannelEntry) -> bool {
        channel.data.lock().modes.encrypted || self.keys.config().required()
    }

    /// Whether a plaintext message from a user of another server is refused,
    /// because this server requires encryption. The sender is told.
    fn refuse_remote_plaintext(&self, source: &str, target_nick: &str, notice: bool) -> bool {
        if !self.keys.config().required() || self.server_source_sid(source).is_some() {
            return false;
        }
        if !notice {
            self.tell_undelivered(
                self.remote_source_user(source),
                target_nick,
                "its server accepts only end-to-end encrypted messages",
            );
        }
        true
    }

    /// Whether the local user `dest` takes no private messages from `source`,
    /// a user of another server: it has the mode `+R`, and the sender no
    /// account. A server that knows the mode refuses them itself. The rest
    /// get here.
    ///
    /// `sender` is the user `source` named when the message began.
    fn is_refused_guest(
        &self,
        source: &str,
        sender: Option<&RemoteUser>,
        dest: &ClientEntry,
    ) -> bool {
        if !dest.data.lock().only_accounts {
            return false;
        }
        // (A server, or a service, is no user.)
        let Some((nick, _)) = source.split_once('!') else {
            return false;
        };
        sender.map_or_else(
            || self.services.find(&self.fold(nick)).is_none(),
            RemoteUser::is_guest,
        )
    }

    /// The user of another server that `source` names now, if it is one.
    fn remote_source_user(&self, source: &str) -> Option<RemoteUser> {
        let (nick, _) = source.split_once('!')?;
        self.find_remote_user(&self.fold(nick))
    }

    /// Refuse a private message for [`Self::is_refused_guest`]. The sender is
    /// told, for a `NOTICE`, too.
    fn refuse_remote_guest(
        &self,
        source: &str,
        sender: Option<RemoteUser>,
        dest: &ClientEntry,
    ) -> bool {
        let refused = self.is_refused_guest(source, sender.as_ref(), dest);
        if refused {
            // (By the nick it has now, if it is still here.)
            let sender = sender.and_then(|u| self.remote_user_in_epoch(&u.uid, &u.epoch));
            self.tell_undelivered(
                sender,
                &dest.nick(),
                "they take private messages only from people with an account",
            );
        }
        refused
    }

    /// Tell `sender`, a user of another server, why their message to
    /// `target_nick` did not arrive.
    fn tell_undelivered(&self, sender: Option<RemoteUser>, target_nick: &str, why: &str) {
        let Some(user) = sender else {
            return;
        };
        let msg = crate::s2s::LinkMessage::UserMessage {
            source: self.info.name.clone(),
            target: user.nick.clone(),
            notice: true,
            msgid: Some(self.history.next_msgid()),
            time_ms: Some(now_millis()),
            tags: None,
            text: format!("Your message to {target_nick} was not delivered: {why}"),
        };
        self.send_towards(&user.server_sid, msg.to_line());
    }

    /// The plugin policy on a private message relayed to the local user
    /// `target`, as on a local one: only where the operator exposes private
    /// messages to plugins, and never on server-originated output (see
    /// `deliver_channel_message`). `None` when a plugin blocks it, else its
    /// text, a rewrite cut to fit the frame. Applied where the recipient
    /// is: a server that only passes the message on keeps out of it.
    fn relayed_private_policy(
        &self,
        source: &str,
        target: &str,
        notice: bool,
        text: &str,
    ) -> Option<String> {
        let Some(host) = self
            .plugins()
            .filter(|_| self.server_source_sid(source).is_none())
        else {
            return Some(text.to_owned());
        };
        let source_nick = source.split('!').next().unwrap_or(source);
        let outcome = host.on_private_message(source_nick, target, text);
        self.apply_plugin_actions(outcome.actions);
        if outcome.verdict == crate::plugin::Verdict::Block {
            return None;
        }
        Some(match outcome.replacement {
            Some(replacement) => crate::command::truncate_to(
                &replacement,
                crate::history::line_text_max(
                    source.len(),
                    if notice { "NOTICE" } else { "PRIVMSG" },
                    target.len(),
                ),
            )
            .to_owned(),
            None => text.to_owned(),
        })
    }

    /// Whether the plugins let a relayed `TAGMSG` pass, as on the sender's
    /// server. Never asked about output of a server.
    fn relayed_tags_pass(&self, source: &str, target: &str, tags: &str, private: bool) -> bool {
        let Some(host) = self
            .plugins()
            .filter(|_| self.server_source_sid(source).is_none())
        else {
            return true;
        };
        let nick = source.split('!').next().unwrap_or(source);
        let outcome = host.on_tagmsg(nick, target, tags, private);
        self.apply_plugin_actions(outcome.actions);
        outcome.verdict != crate::plugin::Verdict::Block
    }

    /// A peer starts relaying a multiline message (`SMULTI +`): collect its
    /// lines until [`Server::remote_batch_close`].
    #[allow(clippy::too_many_arguments)]
    pub fn remote_batch_open(
        &self,
        origin_sid: &str,
        msgid: String,
        source: String,
        target: String,
        notice: bool,
        time_ms: u64,
        tags: Option<String>,
    ) {
        let base = target.trim_start_matches(['@', '+']);
        let (channel, registration) = if self.is_channel(base) {
            self.channel_and_registration(&self.fold(base))
        } else {
            (None, None)
        };
        let recipient = if self.is_channel(base) {
            None
        } else {
            let folded = self.fold(&target);
            match self.find_client(&folded) {
                Some(client) => Some(BatchRecipient::Local(client.id)),
                None => self.find_remote_user(&folded).map(|user| {
                    let (uid, epoch) = self.remote_identity(&user);
                    BatchRecipient::Remote(uid, epoch)
                }),
            }
        };
        let sender = self.remote_source_user(&source);
        let mut open = self.remote_batches.lock();
        if open.len() >= MAX_REMOTE_BATCHES || open.contains_key(&msgid) {
            // Its lines are then delivered one by one, as from an older peer.
            return;
        }
        open.insert(
            msgid,
            RemoteBatch {
                origin_sid: origin_sid.to_owned(),
                source,
                target,
                notice,
                time_ms,
                tags,
                lines: Vec::new(),
                ids: Vec::new(),
                bytes: 0,
                opened: std::time::Instant::now(),
                overflowed: false,
                redacted: false,
                earlier: Vec::new(),
                recipient,
                sender,
                channel,
                registration,
            },
        );
    }

    /// The channel under `folded`, and its registration: read together, so
    /// the registration is the one of that channel, not of another that
    /// took the name meanwhile. No rename runs while they are read (a
    /// rename moves names under `history_move`), so the channel can't move
    /// away and back between the two; one reaped and replaced meanwhile is
    /// seen as another channel, and looked at again. If the name keeps
    /// changing hands, the channel alone (its batch then goes to it while
    /// it is listed, see [`Self::remote_batch_channel`]).
    fn channel_and_registration(&self, folded: &str) -> (Option<Weak<ChannelEntry>>, Option<u64>) {
        let _renames = self.history_move.read();
        let mut found = self.find_channel(folded);
        for _ in 0..3 {
            let Some(channel) = found else {
                return (None, None);
            };
            #[cfg(test)]
            self.open_hook.call("found");
            let registration = self.registration_id(folded);
            #[cfg(test)]
            self.open_hook.call("registration");
            found = self.find_channel(folded);
            if found
                .as_ref()
                .is_some_and(|again| Arc::ptr_eq(again, &channel))
            {
                return (Some(Arc::downgrade(&channel)), registration);
            }
        }
        (found.as_ref().map(Arc::downgrade), None)
    }

    /// Whether a relayed line belongs to a multiline message being collected
    /// from the same peer and source: it is kept for the whole message then,
    /// not delivered on its own.
    pub fn remote_batch_line(
        &self,
        origin_sid: &str,
        source: &str,
        target: &str,
        notice: bool,
        msgid: Option<&str>,
        text: &str,
    ) -> bool {
        let Some(msgid) = msgid else {
            return false;
        };
        // The first line carries the batch msgid itself.
        let (batch, concat) = crate::s2s::parse_batch_line_msgid(msgid).unwrap_or((msgid, false));
        let folded = self.fold(target);
        let mut open = self.remote_batches.lock();
        // Only a line for the same destination, of the same kind, belongs
        // to it; any other is delivered on its own.
        let Some(collecting) = open.get_mut(batch).filter(|b| {
            b.origin_sid == origin_sid
                && b.source == source
                && b.notice == notice
                && b.names(self, &folded)
        }) else {
            return false;
        };
        // The sender's limits hold for what it relays: its lines re-cut to
        // fit the wire are at most its lines plus its bytes over the
        // smallest piece. Past them (a misbehaving peer) the message is
        // dropped whole, not delivered in part.
        if collecting.lines.len() >= MAX_REMOTE_BATCH_LINES
            || collecting.bytes + text.len() > 2 * crate::cap::MULTILINE_MAX_BYTES
        {
            collecting.overflowed = true;
        } else {
            collecting.bytes += text.len() + 1;
            collecting.lines.push((text.to_owned(), concat));
            collecting.ids.push(msgid.to_owned());
            drop(open);
            // A REDACT made here names the line too, for servers older than
            // 1.9.1 that stored it on its own (see `propagate_redact`).
            if msgid != batch {
                self.relayed_lines.lock().note(batch, msgid, None);
            }
        }
        true
    }

    /// A peer finished relaying the multiline message `msgid` (`SMULTI -`):
    /// deliver it to local recipients, record it, and pass it on.
    pub fn remote_batch_close(&self, origin_sid: &str, msgid: &str, source: &str, target: &str) {
        let folded = self.fold(target);
        let ours = self.remote_batches.lock().get(msgid).is_some_and(|b| {
            b.origin_sid == origin_sid && b.source == source && b.names(self, &folded)
        });
        if ours {
            self.deliver_remote_batch(msgid);
        }
    }

    /// A destination was renamed (a channel, or a user's nick) while
    /// multiline messages to it are still being collected: they follow it,
    /// rather than going to whatever takes the old name meanwhile.
    pub fn retarget_remote_batches(&self, old_folded: &str, new_name: &str) {
        for batch in self.remote_batches.lock().values_mut() {
            let (sigil, base) = match batch.target.split_at_checked(1) {
                Some((s @ ("@" | "+"), rest)) if self.is_channel(rest) => (s, rest),
                _ => ("", batch.target.as_str()),
            };
            if self.fold(base) == old_folded {
                let earlier = self.fold(&batch.target);
                batch.earlier.push(earlier);
                batch.target = format!("{sigil}{new_name}");
            }
        }
    }

    /// The link lines the multiline message `msgid` being collected fans out
    /// into when it ends (its lines and frames), for backpressure.
    pub fn remote_batch_frames(&self, msgid: &str) -> usize {
        self.remote_batches
            .lock()
            .get(msgid)
            .map_or(0, |batch| batch.lines.len() + 2)
    }

    /// A multiline message from `origin_sid` whose end never came, and the
    /// link lines it fans out into (see
    /// [`Self::flush_expired_remote_batch`]): one at a time, so the room
    /// waited for is the room it takes.
    pub fn next_expired_remote_batch(&self, origin_sid: &str) -> Option<(String, usize)> {
        self.remote_batches
            .lock()
            .iter()
            .find(|(_, b)| b.origin_sid == origin_sid && b.expired())
            .map(|(id, b)| (id.clone(), b.lines.len() + 2))
    }

    /// Room for the `frames` of a peer's multiline message on the links it
    /// goes out on ([`Self::room_on_links_for`]). Those can change while it
    /// waits (a peer's member joins the channel): then the room is for the
    /// links it goes out on now, waited for again, each time looked at again
    /// once found, until they stay the same or [`LINK_ROOM_WAIT`] has passed
    /// (then what room the links it goes out on have free is held, at once).
    pub async fn room_for_remote_batch(
        &self,
        origin_sid: &str,
        msgid: &str,
        frames: usize,
    ) -> LinkRoom {
        let deadline = tokio::time::Instant::now() + LINK_ROOM_WAIT;
        self.room_for_remote_batch_until(origin_sid, msgid, frames, deadline)
            .await
    }

    /// [`Self::room_for_remote_batch`], waiting until `deadline` at most.
    async fn room_for_remote_batch_until(
        &self,
        origin_sid: &str,
        msgid: &str,
        frames: usize,
        deadline: tokio::time::Instant,
    ) -> LinkRoom {
        let sorted = |mut links: Vec<String>| {
            links.sort();
            links
        };
        let mut links = sorted(self.remote_batch_links(origin_sid, msgid));
        let mut last = false;
        loop {
            let room = self.room_on_links_until(&links, frames, deadline).await;
            let now = sorted(self.remote_batch_links(origin_sid, msgid));
            if now == links || last {
                return room;
            }
            // Past the wait, the room is still for the links it goes out on
            // now: what they have free is held once more, without a wait.
            last = tokio::time::Instant::now() >= deadline;
            drop(room);
            links = now;
        }
    }

    /// The links the multiline message `msgid` being collected from
    /// `origin_sid` goes out on when it is delivered: the other peers with
    /// members of its channel, or the one towards its recipient, as they
    /// are now. Room is waited for on these alone; a link it never reaches
    /// can't hold it up.
    #[must_use]
    pub fn remote_batch_links(&self, origin_sid: &str, msgid: &str) -> Vec<String> {
        let Some(batch) = self.remote_batches.lock().get(msgid).cloned() else {
            return Vec::new();
        };
        let mut links = self.links_towards(&self.remote_batch_target(&batch));
        links.retain(|sid| sid != origin_sid);
        links
    }

    /// The links a message to `target` goes out on: the peers with members
    /// of the channel (with any STATUSMSG prefix), or the one towards a
    /// remote recipient; none for a local one.
    #[must_use]
    pub fn links_towards(&self, target: &str) -> Vec<String> {
        if self.is_channel(target.trim_start_matches(['@', '+'])) {
            self.channel_link_peers(target)
                .map(|peers| peers.into_iter().collect())
                .unwrap_or_default()
        } else if self.find_client(&self.fold(target)).is_some() {
            Vec::new()
        } else {
            self.find_remote_user(&self.fold(target))
                .and_then(|user| self.route_for(&user.server_sid))
                .into_iter()
                .collect()
        }
    }

    /// Wait (up to [`LINK_ROOM_WAIT`] each) until each of the links `sids`
    /// has room for `lines` more lines, and keep it for the caller: no
    /// other block is queued on those links, nor room held there, until
    /// the [`LinkRoom`] returned is dropped. Queue the block first.
    pub async fn room_on_links_for(&self, sids: &[String], lines: usize) -> LinkRoom {
        self.room_on_links_until(sids, lines, tokio::time::Instant::now() + LINK_ROOM_WAIT)
            .await
    }

    /// [`Server::room_on_links_for`], waiting until `deadline` at most:
    /// past it, what room the links have now is held, without a wait.
    pub(crate) async fn room_on_links_until(
        &self,
        sids: &[String],
        lines: usize,
        deadline: tokio::time::Instant,
    ) -> LinkRoom {
        let links: Vec<LinkHandle> = self
            .links
            .iter()
            .filter(|l| sids.contains(&l.sid))
            .map(|l| l.clone())
            .collect();
        // Looked at and filled under the links' gates: another block that
        // also found the room free cannot take it meanwhile. Once all have
        // room together (or the wait is over), it is held as slots at once:
        // nothing is held while waiting, so a slow link does not keep a
        // fast one's queue from draining.
        let Some(gates) = lock_gates(&links, deadline).await else {
            // No room held: the lines go out as they come.
            return LinkRoom {
                links: Vec::new(),
                _gates: Vec::new(),
            };
        };
        let want = |l: &LinkHandle| lines.min(l.tx.max_capacity());
        loop {
            let timed_out = tokio::time::Instant::now() >= deadline;
            let waiting: Vec<&LinkHandle> = links
                .iter()
                .filter(|l| !l.tx.is_closed() && l.tx.capacity() < want(l))
                .collect();
            if waiting.is_empty() || timed_out {
                #[cfg(test)]
                for link in &links {
                    link.room_hook.call("room");
                }
                // Held at once. A line another producer queued since the
                // look can leave a link short: then let all go and wait
                // again, until the wait is over. From taking the slots to
                // holding them as the room (or giving them back), they are
                // pending (`tentative`): a send that finds the queue full
                // of them meanwhile waits and looks again (see
                // [`LinkHandle::queue`]), rather than close the link.
                for link in &links {
                    link.tentative.fetch_add(1, Ordering::SeqCst);
                }
                let held: Vec<Vec<mpsc::OwnedPermit<Bytes>>> = links
                    .iter()
                    .map(|link| {
                        (0..want(link))
                            .map_while(|_| link.tx.clone().try_reserve_owned().ok())
                            .collect()
                    })
                    .collect();
                #[cfg(test)]
                for link in &links {
                    link.room_hook.call("reserved");
                }
                let short = links
                    .iter()
                    .zip(&held)
                    .any(|(l, h)| !l.tx.is_closed() && h.len() < want(l));
                let done = !short || timed_out;
                if done {
                    let holder = Holder::current();
                    for (link, permits) in links.iter().zip(held) {
                        *link.reserved.lock() = Some(Reserved {
                            holder,
                            permits,
                            behind: std::collections::VecDeque::new(),
                        });
                    }
                } else {
                    drop(held);
                    for link in &links {
                        link.given_back.fetch_add(1, Ordering::SeqCst);
                    }
                }
                for link in &links {
                    link.tentative.fetch_sub(1, Ordering::SeqCst);
                }
                if done {
                    if timed_out {
                        for link in waiting {
                            tracing::warn!(event = "link.backpressure_timeout", peer = %link.name, "a link is not draining its send queue");
                        }
                    }
                    break;
                }
            }
            tokio::time::sleep(LINK_ROOM_POLL).await;
        }
        LinkRoom {
            links,
            _gates: gates,
        }
    }

    /// Deliver, with what it has, the multiline message `msgid` from
    /// `origin_sid` whose end never came; it is delivered once.
    pub fn flush_expired_remote_batch(&self, origin_sid: &str, msgid: &str) {
        let expired = self
            .remote_batches
            .lock()
            .get(msgid)
            .is_some_and(|b| b.origin_sid == origin_sid && b.expired());
        if expired {
            self.deliver_remote_batch(msgid);
        }
    }

    /// Deliver the multiline messages a peer whose link went down had not
    /// finished, with the lines that arrived, one at a time: each waits for
    /// room on the links it goes out on, as one whose end never came does
    /// (see [`Self::next_expired_remote_batch`]), so several of them can't
    /// overflow a queue downstream. The waits share one bound,
    /// [`LINK_ROOM_WAIT`]: past it, the rest go out at once, in what room
    /// their links have free then.
    pub async fn flush_remote_batches_of(&self, origin_sid: &str) {
        let deadline = tokio::time::Instant::now() + LINK_ROOM_WAIT;
        loop {
            let next = self
                .remote_batches
                .lock()
                .iter()
                .find(|(_, b)| b.origin_sid == origin_sid)
                .map(|(id, b)| (id.clone(), b.lines.len() + 2));
            let Some((msgid, frames)) = next else {
                return;
            };
            // Past the bound, each holds what room its links have free, at
            // once: on the links it goes out on then, also one that joined
            // during the wait.
            let room = self
                .room_for_remote_batch_until(origin_sid, &msgid, frames, deadline)
                .await;
            if tokio::time::Instant::now() >= deadline {
                tracing::warn!(peer = %origin_sid, "flushing a dropped link's multiline messages without waiting for room");
            }
            self.deliver_remote_batch(&msgid);
            drop(room);
            // Delivered (or dropped) once, whatever became of it.
            self.remote_batches.lock().remove(&msgid);
        }
    }

    /// Deliver (and drop) the collected multiline messages `which` selects.
    fn flush_remote_batches(&self, which: impl Fn(&RemoteBatch) -> bool) {
        let ids: Vec<String> = self
            .remote_batches
            .lock()
            .iter()
            .filter(|(_, b)| which(b))
            .map(|(id, _)| id.clone())
            .collect();
        for msgid in ids {
            self.deliver_remote_batch(&msgid);
        }
    }

    /// A complete multiline message from a peer: to a channel or a user, as
    /// one message, the way a local one is delivered. It stays among the
    /// open ones, where a redaction marks it, until it is committed under
    /// [`Self::history_order`]: a redaction either comes first and it is
    /// dropped, or comes after it is stored, shown and passed on.
    fn deliver_remote_batch(&self, msgid: &str) {
        let Some(mut batch) = self.remote_batches.lock().get(msgid).cloned() else {
            return;
        };
        if !self.settle_remote_sender(msgid, &mut batch) {
            self.remote_batches.lock().remove(msgid);
            return;
        }
        if batch.overflowed {
            self.remote_batches.lock().remove(msgid);
            tracing::warn!(peer = %batch.origin_sid, %msgid, "dropping a relayed multiline message over the limits");
            return;
        }
        if self.is_channel(batch.target.trim_start_matches(['@', '+'])) {
            self.deliver_remote_channel_batch(msgid, batch);
        } else {
            self.deliver_remote_user_batch(msgid, &batch);
        }
    }

    /// Take the open multiline message `msgid` out to commit it, holding
    /// the history order (see [`Self::deliver_remote_batch`]): `None` when
    /// it was redacted meanwhile (or is gone).
    ///
    /// `key_of` names the history the message goes to. A rename meanwhile
    /// moves it (`retarget_remote_batches`; a channel's, under the order of
    /// both names), and so does a login, so the key is checked again once its
    /// order is held, and the batch taken out names its destination as it is
    /// now. The sender is the one the key was made with, and the key returned
    /// is the one whose order is held: whatever changes after that does not
    /// change where this message goes.
    fn take_remote_batch(
        &self,
        msgid: &str,
        key_of: impl Fn(&RemoteBatch) -> String,
    ) -> Option<(parking_lot::MutexGuard<'_, ()>, String, RemoteBatch)> {
        // `key_of` looks up channels and users: not under the lock of the
        // open batches.
        let settled = || {
            let mut batch = self.remote_batches.lock().get(msgid).cloned()?;
            let known = self.settle_remote_sender(msgid, &mut batch);
            Some((batch, known))
        };
        loop {
            let key = key_of(&settled()?.0);
            let order = self.history_order(&key);
            #[cfg(test)]
            self.open_hook.call("ordered");
            let (now, known) = settled()?;
            if key_of(&now) != key {
                continue;
            }
            #[cfg(test)]
            self.open_hook.call("settled");
            let mut batch = self.remote_batches.lock().remove(msgid)?;
            (batch.source, batch.sender) = (now.source, now.sender);
            return (!batch.redacted && known).then_some((order, key, batch));
        }
    }

    /// Let `batch`, the open message `msgid`, name its sender: whoever began
    /// it, as they are now, or as they were last if they left since. (Its
    /// lines would name whoever took their nick.) `false` when they left and
    /// somebody has their nick: nothing can name them any more, and it is
    /// dropped, like a single message is then (see
    /// [`Self::remote_source_authorized`]).
    fn settle_remote_sender(&self, msgid: &str, batch: &mut RemoteBatch) -> bool {
        let Some(began) = batch.sender.take() else {
            return true;
        };
        // Whoever is not found has left, and their last state was kept with
        // the open message before that (see [`Self::keep_batch_sender`]).
        let current = || {
            self.remote_user_in_epoch(&began.uid, &began.epoch)
                .or_else(|| self.remote_batches.lock().get(msgid)?.sender.clone())
                .unwrap_or_else(|| began.clone())
        };
        let (sender, another) = loop {
            let sender = current();
            #[cfg(test)]
            self.open_hook.call("sender");
            let folded = self.fold(&sender.nick);
            let another = match self.find_remote_user(&folded) {
                Some(holder) => self.remote_identity(&holder) != self.remote_identity(&sender),
                None => self.find_client(&folded).is_some(),
            };
            // Renamed since they were looked up, and somebody took that nick:
            // they still have one of their own.
            if another && current().nick != sender.nick {
                continue;
            }
            break (sender, another);
        };
        if batch.source.split('!').next() != Some(sender.nick.as_str()) {
            batch.source = sender.hostmask();
        }
        batch.sender = Some(sender);
        !another
    }

    /// The channel `batch` goes to: the one it was for when it opened,
    /// under whatever name it has now, while it is listed (one reaped while
    /// something still holds it is gone all the same); or, of a registered
    /// one, the next under the same registration.
    fn remote_batch_channel(&self, batch: &RemoteBatch) -> Option<Arc<ChannelEntry>> {
        if let Some(opened) = batch.channel.as_ref().and_then(Weak::upgrade) {
            let name = self.fold(&opened.data.lock().name);
            if self
                .find_channel(&name)
                .is_some_and(|listed| Arc::ptr_eq(&listed, &opened))
            {
                return Some(opened);
            }
        }
        let folded = self.fold(batch.target.trim_start_matches(['@', '+']));
        let channel = self.find_channel(&folded)?;
        (batch.registration.is_some() && self.registration_id(&folded) == batch.registration)
            .then_some(channel)
    }

    /// The user a private `batch` goes to: the one it was for when it
    /// opened, while it is still that user (by its id, or its uid in the
    /// same epoch), whatever nick it has now.
    fn remote_batch_user(
        &self,
        batch: &RemoteBatch,
    ) -> (Option<Arc<ClientEntry>>, Option<RemoteUser>) {
        match &batch.recipient {
            Some(BatchRecipient::Local(id)) => (
                self.client_by_id(*id).filter(|client| {
                    self.find_client(&self.fold(&client.nick()))
                        .is_some_and(|listed| Arc::ptr_eq(&listed, client))
                }),
                None,
            ),
            Some(BatchRecipient::Remote(uid, epoch)) => {
                (None, self.remote_user_in_epoch(uid, epoch))
            }
            None => (None, None),
        }
    }

    /// Where `batch` goes now, as a message target: its channel (with any
    /// STATUSMSG prefix) or user under the name it has now; the name it
    /// was sent to when that is gone.
    fn remote_batch_target(&self, batch: &RemoteBatch) -> String {
        let (sigil, base) = match batch.target.split_at_checked(1) {
            Some((s @ ("@" | "+"), rest)) if self.is_channel(rest) => (s, rest),
            _ => ("", batch.target.as_str()),
        };
        if self.is_channel(base) {
            return match self.remote_batch_channel(batch) {
                Some(channel) => format!("{sigil}{}", channel.data.lock().name),
                None => batch.target.clone(),
            };
        }
        match self.remote_batch_user(batch) {
            (Some(client), _) => client.nick(),
            (None, Some(user)) => user.nick,
            (None, None) => batch.target.clone(),
        }
    }

    /// A remote user's identity across nick changes: its uid, and the
    /// epoch it has here (see `remote_epochs`).
    pub(crate) fn remote_identity(&self, user: &RemoteUser) -> (String, String) {
        (user.uid.clone(), user.epoch.clone())
    }

    /// The remote user `uid` names, while it is the one of `epoch`.
    pub(crate) fn remote_user_in_epoch(&self, uid: &str, epoch: &str) -> Option<RemoteUser> {
        let user = self.remote_user_by_uid(uid)?;
        (self.remote_identity(&user).1 == epoch).then_some(user)
    }

    fn deliver_remote_channel_batch(&self, msgid: &str, snapshot: RemoteBatch) {
        let base_of = |target: &str| target.trim_start_matches(['@', '+']).to_owned();
        let Some(bound) = self.remote_batch_channel(&snapshot) else {
            self.remote_batches.lock().remove(msgid);
            return;
        };
        // A batch is never encrypted (see `deliver_channel_message`).
        if self.server_source_sid(&snapshot.source).is_none()
            && self.channel_requires_encryption(&bound)
        {
            self.remote_batches.lock().remove(msgid);
            return;
        }
        let base_name = bound.data.lock().name.clone();
        let source_nick = snapshot
            .source
            .split('!')
            .next()
            .unwrap_or(&snapshot.source);
        // The plugin policy, line by line as for a local batch (and never
        // for server-originated output, see `deliver_channel_message`).
        let from_server = self.server_source_sid(&snapshot.source).is_some();
        let mut lines = Vec::with_capacity(snapshot.lines.len());
        let mut ids = Vec::with_capacity(snapshot.lines.len());
        for ((text, concat), id) in snapshot.lines.iter().zip(&snapshot.ids) {
            let text = match self.plugins().filter(|_| !from_server) {
                Some(host) => {
                    let outcome = host.on_channel_message(source_nick, &base_name, text);
                    self.apply_plugin_actions(outcome.actions);
                    if outcome.verdict == crate::plugin::Verdict::Block {
                        continue;
                    }
                    outcome.replacement.unwrap_or_else(|| text.clone())
                }
                None => text.clone(),
            };
            lines.push((text, *concat));
            ids.push(id.clone());
        }
        // Committed in the history order (see `deliver_remote_batch`) of
        // the channel it goes to, under the name it has now; the plugins
        // ran before it.
        let Some((_order, _, batch)) =
            self.take_remote_batch(msgid, |b| self.fold(&base_of(&self.remote_batch_target(b))))
        else {
            return;
        };
        let status = match batch.target.split_at_checked(1) {
            Some(("@", rest)) if self.is_channel(rest) => Some(true),
            Some(("+", rest)) if self.is_channel(rest) => Some(false),
            _ => None,
        };
        let Some(channel) = self.remote_batch_channel(&batch) else {
            return;
        };
        // Under the name the channel has now (with any STATUSMSG prefix):
        // the lines are cut to fit it.
        let display = channel.data.lock().name.clone();
        let folded = self.fold(&display);
        let wire_target_len = display.len() + usize::from(status.is_some());
        // A plugin's rewrite fits the frame (`:<source> <COMMAND> <target> :`).
        let max = crate::history::line_text_max(
            batch.source.len(),
            if batch.notice { "NOTICE" } else { "PRIVMSG" },
            wire_target_len,
        );
        for (text, _) in &mut lines {
            let fitted = crate::command::truncate_to(text, max).len();
            text.truncate(fitted);
        }
        if lines.iter().all(|(text, _)| text.is_empty()) {
            return;
        }
        let (account, bot, oper, sender) = remote_user_meta(batch.sender.as_ref());
        let joined = join_batch_lines(&lines);
        if status.is_none() {
            self.record_channel_history(
                &folded,
                Some(&channel),
                Arc::new(crate::history::StoredMessage {
                    withheld_from: None,
                    tags: crate::history::kept_tags(batch.tags.as_deref()),
                    bot,
                    msgid: msgid.to_owned(),
                    time_ms: batch.time_ms,
                    source: batch.source.clone(),
                    account: account.clone(),
                    kind: message_kind(batch.notice),
                    target: display.clone(),
                    text: joined.clone(),
                }),
            );
        }
        let wire_target = match status {
            Some(true) => format!("@{display}"),
            Some(false) => format!("+{display}"),
            None => display.clone(),
        };
        let message = RemoteMultiline {
            msgid,
            source: &batch.source,
            target: &wire_target,
            notice: batch.notice,
            time_ms: batch.time_ms,
            tags: batch.tags.as_deref(),
            account: account.clone(),
            sender,
            bot,
            oper,
        };
        // The local members it reaches (a STATUSMSG batch: those holding the
        // status), each as one message (see `RemoteParts::send_to`).
        let members: Vec<Arc<ClientEntry>> = channel
            .data
            .lock()
            .members
            .values()
            .filter(|m| status.is_none_or(|op_only| m.prefix.op || (!op_only && m.prefix.voice)))
            .map(|m| m.entry.clone())
            .collect();
        let mut parts = message.parts(&self.history, &lines);
        for member in &members {
            parts.send_to(member);
        }
        let first = parts.first.take();
        if status.is_none()
            && !batch.notice
            && crate::webpush::pushable(&joined)
            && let Some(event) = first
        {
            self.push_mentions(&channel, &event, &joined, None, account.as_deref());
        }
        // On to the other peers with members, as one message again.
        if let Some(peers) = self.channel_link_peers(&wire_target) {
            let frames = message.frames(&lines, &ids, true);
            for peer in peers {
                if peer == batch.origin_sid {
                    continue;
                }
                for frame in &frames {
                    self.send_to_link(&peer, frame.clone());
                }
            }
        }
    }

    fn deliver_remote_user_batch(&self, msgid: &str, snapshot: &RemoteBatch) {
        // The plugin policy, line by line as for a local batch, for a local
        // recipient (one it only passes through towards stays out, see
        // `relayed_private_policy`). Run before the commit, as for a
        // channel's.
        let Some(recipient) = snapshot.recipient.clone() else {
            // For nobody here when it opened: nobody gets it.
            self.remote_batches.lock().remove(msgid);
            return;
        };
        let refused = |client: Arc<ClientEntry>| {
            self.refuse_remote_guest(&snapshot.source, snapshot.sender.clone(), &client)
        };
        if matches!(recipient, BatchRecipient::Local(_))
            && (self.remote_batch_user(snapshot).0.is_some_and(refused)
                || self.refuse_remote_plaintext(
                    &snapshot.source,
                    &self.remote_batch_target(snapshot),
                    snapshot.notice,
                ))
        {
            self.remote_batches.lock().remove(msgid);
            return;
        }
        let policed = matches!(recipient, BatchRecipient::Local(_)).then(|| {
            let target_nick = self.remote_batch_target(snapshot);
            snapshot
                .lines
                .iter()
                .filter_map(|(text, concat)| {
                    self.relayed_private_policy(
                        &snapshot.source,
                        &target_nick,
                        snapshot.notice,
                        text,
                    )
                    .map(|text| (text, *concat))
                })
                .collect::<Vec<_>>()
        });
        // Committed in the history order (see `deliver_remote_batch`), to
        // the recipient as it is named now.
        let key_of = |b: &RemoteBatch| {
            let target = self.fold(&self.remote_batch_target(b));
            match &b.sender {
                Some(sender) => self.dm_key_with_remote(&target, sender),
                None => self.dm_key(b.source.split('!').next().unwrap_or(&b.source), &target),
            }
        };
        let Some((_order, key, mut batch)) = self.take_remote_batch(msgid, key_of) else {
            return;
        };
        if batch.lines.iter().all(|(text, _)| text.is_empty()) {
            return;
        }
        let (account, bot, oper, sender) = remote_user_meta(batch.sender.as_ref());
        // Only the user it was for when it opened gets it, under the name
        // it has now: not one that took that name since it left.
        let (client, remote) = self.remote_batch_user(&batch);
        if let Some(client) = client {
            let Some(lines) = policed else {
                return;
            };
            if lines.iter().all(|(text, _)| text.is_empty()) {
                return;
            }
            // The recipient's SILENCE list applies to remote senders too, and
            // to its history.
            if client.silences(&batch.source, self.info.casemapping) {
                return;
            }
            batch.lines = lines;
            let target_nick = client.nick();
            let joined = join_batch_lines(&batch.lines);
            self.history.record(
                &key,
                Arc::new(crate::history::StoredMessage {
                    withheld_from: None,
                    tags: crate::history::kept_tags(batch.tags.as_deref()),
                    bot,
                    msgid: msgid.to_owned(),
                    time_ms: batch.time_ms,
                    source: batch.source.clone(),
                    account: account.clone(),
                    kind: message_kind(batch.notice),
                    target: target_nick.clone(),
                    text: joined.clone(),
                }),
            );
            let message = RemoteMultiline {
                msgid,
                source: &batch.source,
                target: &target_nick,
                notice: batch.notice,
                time_ms: batch.time_ms,
                tags: batch.tags.as_deref(),
                account: account.clone(),
                sender,
                bot,
                oper,
            };
            // Each device as it negotiated, the whole message at once.
            let mut parts = message.parts(&self.history, &batch.lines);
            parts.send_to(&client);
            let first = parts.first.take();
            if !batch.notice
                && crate::webpush::pushable(&joined)
                && let Some(event) = first
            {
                self.push_to(&client, &event, account.as_deref());
            }
        } else if let Some(remote) = remote {
            // Multi-hop: on towards the target's server, still one message.
            let message = RemoteMultiline {
                msgid,
                source: &batch.source,
                target: &remote.nick,
                notice: batch.notice,
                time_ms: batch.time_ms,
                tags: batch.tags.as_deref(),
                account,
                sender,
                bot,
                oper,
            };
            for frame in message.frames(&batch.lines, &batch.ids, false) {
                self.send_towards(&remote.server_sid, frame);
            }
        }
    }

    /// The directly linked peers that route a member of `channel_name` (a
    /// STATUSMSG sigil is ignored), or `None` when there are none.
    pub fn channel_link_peers(&self, channel_name: &str) -> Option<HashSet<String>> {
        if self.links.is_empty() {
            return None;
        }
        let folded = self.fold(channel_name.trim_start_matches(['@', '+']));
        let channel = self.find_channel(&folded)?;
        self.peers_of_channel(&channel)
    }

    /// [`Self::channel_link_peers`] of `channel` itself, while it is listed
    /// under the name it has: one reaped meanwhile reaches nobody (not the
    /// channel that took its name since).
    #[must_use]
    pub fn bound_channel_link_peers(&self, channel: &Arc<ChannelEntry>) -> Option<HashSet<String>> {
        if self.links.is_empty() {
            return None;
        }
        let folded = self.fold(&channel.data.lock().name);
        if !self
            .find_channel(&folded)
            .is_some_and(|listed| Arc::ptr_eq(&listed, channel))
        {
            return None;
        }
        self.peers_of_channel(channel)
    }

    /// The directly-linked peers routing the remote members of `channel`.
    fn peers_of_channel(&self, channel: &Arc<ChannelEntry>) -> Option<HashSet<String>> {
        let sids: HashSet<String> = channel
            .data
            .lock()
            .remote_members
            .values()
            .map(|m| m.server_sid.clone())
            .collect();
        if sids.is_empty() {
            return None;
        }
        Some(sids.iter().filter_map(|sid| self.route_for(sid)).collect())
    }

    /// The account, the bot and the oper flag, and the ID of a relayed
    /// message's remote source. Extracts the values and returns immediately, so the `remote_users` shard guard
    /// is never held across delivery fan-out (which could block writers or
    /// deadlock if a delivery path touched the same shard).
    ///
    /// `source` is the full source: a user is always a full mask, and a bare
    /// name is a server (which may share its name with a user) that must not
    /// borrow that user's tags.
    fn remote_source_meta(&self, source: &str) -> (Option<String>, bool, bool, Option<String>) {
        remote_user_meta(self.remote_source_user(source).as_ref())
    }

    /// An event `source` (a remote user's mask or nick, or a server name)
    /// caused, tagged for each local recipient like a local user's would be:
    /// `time`, `account`, `bot` and `draft/oper` (IRCv3 server-time,
    /// account-tag, bot-mode, oper-tag).
    pub(crate) fn remote_event(&self, source: &str, body: String) -> crate::deliver::Event {
        // A user source is always a full mask; a bare name is a server
        // (which may share its name with a user) and gets only `time`.
        let (account, bot, oper, _) = self.remote_source_meta(source);
        crate::deliver::Event::new(body)
            .with_time(format_server_time(now_millis()))
            .with_account(account)
            .with_bot(bot)
            .with_oper(oper)
    }

    /// [`Server::remote_event`] for a known remote user.
    fn remote_user_event(&self, user: &RemoteUser, body: String) -> crate::deliver::Event {
        crate::deliver::Event::new(body)
            .with_time(format_server_time(now_millis()))
            .with_account(user.account.clone())
            .with_bot(user.bot)
            .with_oper(user.oper)
    }

    /// Deliver a relayed `TAGMSG` (tags-only message) to local recipients and
    /// forward it onward: to peers with members for a channel target, or along
    /// the route to a remote user's server.
    pub fn deliver_tagmsg(
        &self,
        origin_sid: &str,
        source: &str,
        target: &str,
        tags: &str,
        origin: Option<(String, u64)>,
    ) {
        // A user cannot make a preview, whatever their server lets through.
        let cleaned;
        let tags = if self.server_source_sid(source).is_none() {
            cleaned = crate::preview::without_preview(tags);
            cleaned.as_str()
        } else {
            tags
        };
        if tags.is_empty() {
            return;
        }
        let (account, bot, oper, sender) = self.remote_source_meta(source);
        let marked = tags;
        let (part, tags) = crate::botcmds::Part::unmark(tags);
        // Call signalling only ever goes to a user, and only to connections
        // that negotiated `ferrix.chat/calls` (never as chat to others).
        let call_frame = tags
            .split(';')
            .any(|t| t.split('=').next() == Some(crate::calls::CALL_TAG));
        if call_frame {
            if self.is_channel(target) {
                return;
            }
            if let Some(client) = self.find_client(&self.fold(target)) {
                // The calls policy picks the device(s): every ringing one,
                // the one a call is bound to, or none.
                let only = match crate::calls::inbound_frame(self, source, &client, tags) {
                    crate::calls::Inbound::Drop => return,
                    crate::calls::Inbound::All => None,
                    crate::calls::Inbound::Only(conn) => Some(conn),
                };
                let event =
                    crate::deliver::Event::new(format!(":{source} TAGMSG {}", client.nick()))
                        .with_client_tags(tags.to_owned())
                        .with_time(format_server_time(now_millis()))
                        .with_account(account)
                        .with_bot(bot)
                        .with_oper(oper);
                for conn in crate::calls::call_connections(&client, true, only) {
                    conn.send_direct(event.render_for(conn.own_caps()));
                }
                return;
            }
        }
        let (status, channel_name) = crate::command::split_status(self, target);
        if self.is_channel(channel_name) {
            let folded = self.fold(channel_name);
            let Some(channel) = self.find_channel(&folded) else {
                return;
            };
            let (display, hides_members) = {
                let d = channel.data.lock();
                (d.name.clone(), d.modes.quiet || d.modes.anonymous)
            };
            if !self.relayed_tags_pass(source, &display, tags, false) {
                return;
            }
            if self.channel_requires_encryption(&channel) && crate::e2ee::tags_are_plaintext(tags) {
                return;
            }
            // A link preview may cross the deletion of its message. In the
            // history order: a deletion comes before this, or after it.
            let preview = crate::preview::is_preview(tags);
            let _order = preview.then(|| self.history_order(&folded));
            let gone = |tag: &str| {
                tag.split_once('=').is_some_and(|(key, msgid)| {
                    matches!(key, "+reply" | "+draft/reply") && self.history.was_redacted(msgid)
                })
            };
            if preview && tags.split(';').any(gone) {
                return;
            }
            // The origin's id and time where it sent them (a 1.8 server), so a
            // redaction of the event finds this copy too.
            let (msgid, now_ms) = origin
                .clone()
                .unwrap_or_else(|| (self.history.next_msgid(), now_millis()));
            let wire_target = crate::command::status_target(status, &display);
            let event = crate::deliver::Event::new(format!(":{source} TAGMSG {wire_target}"))
                .with_client_tags(tags.to_owned())
                .with_time(format_server_time(now_ms))
                .with_msgid(msgid.clone())
                .with_account(account.clone())
                .with_sender(sender)
                .with_bot(bot)
                .with_oper(oper);
            crate::deliver::tags_to_channel(&channel, &event, part.as_ref(), status, None);
            // Kept like on the sender's server: reactions, their withdrawal
            // and `+draft/persist` replay to event-playback clients here too
            // (typing and other ephemeral tags do not).
            // So are link previews; a server's name gives no member away.
            let persist = crate::history::tags_are_kept(tags);
            if (preview || (persist && !hides_members)) && status.is_none() {
                self.record_channel_history(
                    &folded,
                    Some(&channel),
                    Arc::new(crate::history::StoredMessage {
                        withheld_from: None,
                        tags: None,
                        bot,
                        msgid: msgid.clone(),
                        time_ms: now_ms,
                        source: source.to_owned(),
                        account,
                        kind: crate::history::MessageKind::Tagmsg,
                        target: display.clone(),
                        text: tags.to_owned(),
                    }),
                );
            }
            self.relay_tagmsg(
                source,
                &wire_target,
                marked,
                Some(origin_sid),
                Some((msgid.as_str(), now_ms)),
            );
        } else if let Some(client) = self.find_client(&self.fold(target)) {
            if self.keys.config().required() && crate::e2ee::tags_are_plaintext(tags) {
                return;
            }
            // (Nobody is told: most of these say that somebody is typing.)
            if client.silences(source, self.info.casemapping)
                || self.is_refused_guest(source, self.remote_source_user(source).as_ref(), &client)
                || !self.relayed_tags_pass(source, target, tags, true)
            {
                return;
            }
            // The origin's id and time where it sent them (a 1.8 server), so a
            // redaction of the event finds this copy too.
            let (msgid, now_ms) = origin
                .clone()
                .unwrap_or_else(|| (self.history.next_msgid(), now_millis()));
            // Kept like a local DM's: reactions, their withdrawal and
            // `+draft/persist` replay here too (typing does not).
            let persist = crate::history::tags_are_kept(tags);
            if persist {
                let source_nick = source.split('!').next().unwrap_or(source);
                self.history.record(
                    &self.dm_key(source_nick, &self.fold(target)),
                    Arc::new(crate::history::StoredMessage {
                        withheld_from: None,
                        tags: None,
                        bot,
                        msgid: msgid.clone(),
                        time_ms: now_ms,
                        source: source.to_owned(),
                        account: account.clone(),
                        kind: crate::history::MessageKind::Tagmsg,
                        target: client.nick(),
                        text: tags.to_owned(),
                    }),
                );
            }
            if client.caps().has(crate::cap::Cap::MessageTags) {
                let event =
                    crate::deliver::Event::new(format!(":{source} TAGMSG {}", client.nick()))
                        .with_client_tags(tags.to_owned())
                        .with_time(format_server_time(now_ms))
                        .with_msgid(msgid)
                        .with_account(account)
                        .with_sender(sender)
                        .with_bot(bot)
                        .with_oper(oper);
                match &part {
                    Some(part) => crate::deliver::to_client_in_batch(&client, &event, part),
                    None => crate::deliver::to_client(&client, &event),
                }
            }
        } else if let Some(remote) = self.find_remote_user(&self.fold(target)) {
            // Multi-hop: pass it along towards the target's server.
            let msg = crate::s2s::LinkMessage::TagMessage {
                source: source.to_owned(),
                target: remote.nick.clone(),
                tags: marked.to_owned(),
                origin: origin.clone(),
            };
            self.send_towards(&remote.server_sid, msg.to_line());
        }
    }

    /// Send the preview of the first link in a local user's message to
    /// `channel`, once the page has been read. `user` is whom the limit is
    /// counted for. Only the server a message was sent on does this.
    pub fn preview_link(
        self: &Arc<Self>,
        channel: &Arc<ChannelEntry>,
        msgid: &str,
        text: &str,
        user: &str,
    ) {
        if !self.previews.enabled() || channel.data.lock().modes.no_previews {
            return;
        }
        let Some((link, place)) = self.previews.admit(user, text) else {
            return;
        };
        let stored = |server: &Self| {
            let folded = server.fold(&channel.data.lock().name);
            server.history.find(&folded, msgid).is_some()
        };
        let was_stored = stored(self);
        let (server, channel, msgid) = (self.clone(), channel.clone(), msgid.to_owned());
        tokio::spawn(async move {
            let preview = server.previews.preview(&link).await;
            drop(place);
            if let Some(preview) = preview {
                server.publish_preview(&channel, &msgid, was_stored, &preview);
            }
        });
    }

    /// Send `preview` to `channel` unless message `msgid`, which `was_stored`
    /// when the page was asked for, is deleted by now. From that check to the
    /// relay in the channel's history order, as a deletion is: it comes
    /// either before the check, or after the preview.
    fn publish_preview(
        &self,
        channel: &Arc<ChannelEntry>,
        msgid: &str,
        was_stored: bool,
        preview: &crate::preview::Preview,
    ) {
        let (display, folded, _order) = loop {
            let display = channel.data.lock().name.clone();
            let folded = self.fold(&display);
            let order = self.history_order(&folded);
            // (A rename holds the orders of both names.)
            if channel.data.lock().name == display {
                break (display, folded, order);
            }
        };
        let unwanted = channel.data.lock().modes.no_previews;
        let live = self
            .find_channel(&folded)
            .is_some_and(|now| Arc::ptr_eq(&now, channel));
        // (A quick deletion may have come before `was_stored`.)
        let deleted = self.history.was_redacted(msgid)
            || (was_stored && self.history.find(&folded, msgid).is_none());
        // Nor is one sent that was being read when previews were turned off.
        if unwanted || !live || deleted || !self.previews.enabled() {
            return;
        }
        let tags = self.previews.tags(preview, msgid);
        let source = self.info.name.clone();
        let (id, now_ms) = (self.history.next_msgid(), now_millis());
        let event = crate::deliver::Event::new(format!(":{source} TAGMSG {display}"))
            .with_client_tags(tags.clone())
            .with_time(format_server_time(now_ms))
            .with_msgid(id.clone());
        // Recorded first, like messages.
        self.record_channel_history(
            &folded,
            Some(channel),
            Arc::new(crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: id.clone(),
                time_ms: now_ms,
                source: source.clone(),
                account: None,
                kind: crate::history::MessageKind::Tagmsg,
                target: display.clone(),
                text: tags.clone(),
            }),
        );
        crate::deliver::to_channel_capped_status(
            channel,
            &event,
            crate::cap::Cap::MessageTags,
            None,
            None,
        );
        self.relay_tagmsg(&source, &display, &tags, None, Some((&id, now_ms)));
    }

    /// Relay a `TAGMSG` to each peer that has a member of `channel_display`
    /// (a STATUSMSG sigil included, except `origin_sid`), mirroring [`Server::relay_channel_message`].
    pub fn relay_tagmsg(
        &self,
        source: &str,
        channel_display: &str,
        tags: &str,
        origin_sid: Option<&str>,
        origin: Option<(&str, u64)>,
    ) {
        if self.links.is_empty() {
            return;
        }
        let Some(peers) = self.channel_link_peers(channel_display) else {
            return;
        };
        let bytes = crate::s2s::LinkMessage::TagMessage {
            source: source.to_owned(),
            target: channel_display.to_owned(),
            tags: tags.to_owned(),
            origin: origin.map(|(id, t)| (id.to_owned(), t)),
        }
        .to_line();
        for peer in peers {
            if Some(peer.as_str()) == origin_sid {
                continue;
            }
            self.send_to_link(&peer, bytes.clone());
        }
    }

    /// Route a locally-originated `TAGMSG` to a remote user's server.
    pub fn send_tagmsg_towards(&self, sid: &str, source: &str, target: &str, tags: &str) {
        self.send_tagmsg_towards_as(sid, source, target, tags, None);
    }

    /// [`Server::send_tagmsg_towards`] with the origin's msgid and time
    /// (a persistent `TAGMSG` the target's server keeps under that id).
    pub fn send_tagmsg_towards_as(
        &self,
        sid: &str,
        source: &str,
        target: &str,
        tags: &str,
        origin: Option<(&str, u64)>,
    ) {
        let msg = crate::s2s::LinkMessage::TagMessage {
            source: source.to_owned(),
            target: target.to_owned(),
            tags: tags.to_owned(),
            origin: origin.map(|(id, t)| (id.to_owned(), t)),
        };
        self.send_towards(sid, msg.to_line());
    }

    /// The store of registrations, bans and accounts, with `[persistence]`.
    pub(crate) fn chanreg_store(&self) -> Option<&ChanRegStore> {
        self.chanreg.get()
    }

    /// The current message-of-the-day.
    #[must_use]
    pub fn motd(&self) -> Vec<String> {
        self.motd.read().clone()
    }

    /// Record the config path so `REHASH` can re-read it.
    pub fn set_config_path(&self, path: PathBuf) {
        *self.config_path.lock() = Some(path);
    }

    /// Reload the config file and re-apply accounts, opers, bans, and MOTD
    /// without dropping connections (`REHASH`).
    ///
    /// # Errors
    ///
    /// Returns a message if the config cannot be read/parsed or has no path.
    pub fn rehash(&self) -> Result<(), String> {
        let path = self
            .config_path
            .lock()
            .clone()
            .ok_or_else(|| "no config path recorded".to_owned())?;
        // Held from reading the file on: two REHASHes (or a REHASH and a
        // certificate reload) install in the order they read.
        let _tls_reload = self.tls_reload.lock();
        let config = Config::load(&path).map_err(|e| e.to_string())?;

        // Stage every reloadable piece first — nothing is committed until all
        // of them validate, so a failed REHASH leaves the prior configuration
        // (TLS material included) entirely unchanged.
        let staged_tls = if self.tls.get().is_some() {
            Some(
                crate::tls::build_server_config(&config.tls)
                    .map_err(|e| format!("reloading TLS material: {e}"))?,
            )
        } else {
            None
        };
        // Rebuild the outbound-link client TLS unconditionally (TLS material is
        // always present in a running server). Keeping it in step with the
        // startup attach means operator `CONNECT` and outbound reconnects always
        // present the freshly reloaded certificate, even for links that only
        // appear in the config after this `REHASH`.
        let link_client = Some(
            crate::tls::build_link_client_config(&config.tls)
                .map_err(|e| format!("building link client TLS: {e}"))?,
        );

        // Only after all validation succeeds, commit the configuration.
        self.apply_config(&config)?;
        // Plugin grants are re-applied to the running plugins: a capability
        // removed from the file stops working now, not at the next restart.
        if let (Some(host), Some(plugins_cfg)) = (self.plugin_host(), &config.plugins) {
            // For those that are loaded or replaced from now on.
            host.configure(plugins_cfg);
            for (plugin, capability) in host.update_grants(&plugins_cfg.grants) {
                tracing::warn!(event = "plugin.revoked", %plugin, %capability, "plugin grant revoked by REHASH");
                self.notice_opers(&format!(
                    "Plugin {plugin}: grant {capability} revoked (REHASH)"
                ));
            }
        }
        if let (Some(tls), Some(staged)) = (self.tls.get(), staged_tls) {
            tls.install(staged);
        }
        *self.link_client_config.write() = link_client;
        self.note_tls_material(&config.tls);
        Ok(())
    }

    /// Reload only the TLS certificate/key (file watch, ACME renewal) — the
    /// same staging as `REHASH`: nothing is installed unless both the server
    /// and the link-client configs build, so a broken pair keeps the old one.
    ///
    /// # Errors
    ///
    /// Returns a message if no TLS config is known or the material is bad.
    pub fn reload_tls_material(&self) -> Result<(), String> {
        let _tls_reload = self.tls_reload.lock();
        let cfg = self
            .tls_config
            .read()
            .clone()
            .ok_or_else(|| "no TLS configuration applied".to_owned())?;
        let staged = crate::tls::build_server_config(&cfg).map_err(|e| format!("{e:#}"))?;
        let link_client =
            crate::tls::build_link_client_config(&cfg).map_err(|e| format!("{e:#}"))?;
        if let Some(tls) = self.tls.get() {
            tls.install(staged);
        }
        *self.link_client_config.write() = Some(link_client);
        self.note_tls_material(&cfg);
        Ok(())
    }

    /// Record the served certificate's expiry for `/metrics`.
    pub fn note_tls_material(&self, cfg: &crate::config::TlsConfig) {
        let not_after = crate::tls::leaf_not_after(cfg).unwrap_or(0);
        self.metrics
            .tls_cert_not_after
            .store(not_after, Ordering::Relaxed);
    }

    /// The `[tls]` section last applied.
    #[must_use]
    pub fn tls_config(&self) -> Option<crate::config::TlsConfig> {
        self.tls_config.read().clone()
    }

    /// Apply the auth/MOTD portions of `config` (used at startup and by `REHASH`).
    ///
    /// # Errors
    ///
    /// Returns a message if a password fails to hash or an operator lacks one.
    pub fn apply_config(&self, config: &Config) -> Result<(), String> {
        // First, as this reads a file: if that fails, nothing has changed.
        let providers = config.external_providers().map_err(|e| e.to_string())?;
        for warning in config.warnings() {
            tracing::warn!(event = "config.warning", "{warning}");
        }
        *self.nick_change_limit.write() = (
            config.limits.nick_changes,
            config.limits.nick_change_window_secs,
        );
        *self.admin_info.write() = [
            config.server.admin_location.clone(),
            config.server.admin_organization.clone(),
            config.server.admin_contact.clone(),
        ];
        let offered_before = self.offered_caps();
        // Aside first: hashing takes a while, and may fail.
        let seeds = AccountStore::new(self.info.casemapping);
        let external = |name: &str| self.accounts.external_account(name).is_some();
        let was_external: Vec<_> = config
            .accounts
            .iter()
            .map(|account| (&account.name, external(&account.name)))
            .collect();
        for account in &config.accounts {
            if let Some(hash) = &account.password_hash {
                seeds.upsert_password(&account.name, hash.clone());
            } else if let Some(password) = &account.password {
                seeds.set_password(&account.name, password)?;
            }
            // A `password_hash` account has no recoverable plaintext, so SCRAM
            // credentials must be supplied explicitly (`ferrixd hash-password`
            // prints both). Without them SCRAM is simply unavailable for that
            // account and clients fall back to PLAIN.
            if let Some(token) = &account.scram {
                let creds = crate::scram::ScramCreds::decode(token).ok_or_else(|| {
                    format!("account {}: malformed scram credential", account.name)
                })?;
                seeds.upsert_scram(&account.name, creds);
            }
            if account.external {
                seeds.seed_external(&account.name);
            }
            for fingerprint in &account.fingerprints {
                seeds.add_fingerprint(&account.name, fingerprint.to_lowercase());
            }
        }
        let all_known = {
            let _io = self.account_io.lock();
            let (stored, all_known) = self.stored_accounts();
            self.accounts.reseed(seeds, stored);
            all_known
        };
        // To the central login or back: what was issued to whoever logged in
        // the other way.
        for (account, was) in was_external {
            if external(account) != was {
                self.revoke_web_tokens_of(account, crate::account::AccountKey::default());
            }
        }

        self.opers.clear();
        {
            let mut blocks = self.oper_blocks.write();
            blocks.clear();
            for oper in &config.operators {
                let hash = match (&oper.password_hash, &oper.password) {
                    (Some(hash), _) => hash.clone(),
                    (None, Some(password)) => AccountStore::hash_password_random(password)?,
                    (None, None) => return Err(format!("operator {} has no password", oper.name)),
                };
                self.opers.upsert_password(&oper.name, hash);
                blocks.insert(
                    self.fold(&oper.name),
                    crate::oper::OperBlock {
                        display: oper.name.clone(),
                        hosts: oper.hosts.clone(),
                        privileges: config.oper_privileges(oper),
                    },
                );
            }
        }

        self.set_config_bans(&config.bans);

        *self.motd.write() = config.server.motd.clone();
        self.set_client_password(config.server.password.clone());
        *self.webirc.write() = config.webirc.clone();
        self.services.set_configs(config.services.clone());
        *self.tls_config.write() = Some(config.tls.clone());
        self.tls_changed.notify_one();
        self.nicks.set_policy(config.nicks.clone());
        self.dnsbl.set_config(config.dnsbl.clone());
        self.host_names.set_config(config.dns.clone());
        self.proxies.set_config(&config.proxy);
        *self.multiclient.write() = config.multiclient.clone();
        self.calls.set_config(config.calls.clone());
        self.keys.set_config(config.e2ee.clone());
        self.webpush.set_config(config.webpush.clone());
        self.previews.set_config(
            config.link_previews.clone(),
            config
                .web
                .as_ref()
                .map(|web| web.base_url(&config.server.name)),
            std::iter::once(&config.server.name)
                .chain(config.tls.acme.iter().flat_map(|acme| &acme.domains))
                .filter(|name| !name.contains('*'))
                .cloned()
                .collect(),
        );
        self.updates.set_config(config.updates.clone());
        self.reporting.set_config(config.reporting.clone());
        // With persistence, the key is loaded (or created and saved) once
        // the store is attached; without, it is created here.
        if config.persistence.is_none() || self.chanreg.get().is_some() {
            self.ensure_vapid();
        }
        let sasl_before = self.sasl_mechanisms();
        self.passkeys.set(config.relying_party().ok().flatten());
        self.external.set(providers);
        let sasl = self.sasl_mechanisms();
        if sasl != sasl_before {
            self.send_cap_changes(Some(&format!("sasl={sasl}")), None);
        }
        if let Some(host) = self.filehost.get() {
            host.set_config(config.filehost.clone());
        }
        let required_before = self.registration.account_required();
        self.registration
            .set_config(config.account_registration.clone());
        let required = self.registration.account_required();
        if required != required_before {
            self.announce_isupport(crate::verify::account_required_change(required));
        }
        *self.link_configs.write() = config.links.clone();
        *self.toggle_base.write() = crate::overrides::Base {
            registration: true,
            calls: config.calls.enabled,
            e2ee: config.e2ee.enabled,
            multiclient: config.multiclient.enabled,
        };
        self.apply_toggles();
        self.announce_cap_changes(&offered_before);
        self.sync_all_commands();

        if all_known {
            self.forget_channels_of_gone_accounts();
        }
        self.note_config_accounts(config.accounts.iter().map(|a| self.fold(&a.name)).collect());
        Ok(())
    }

    /// The configuration has the accounts `now` (folded): log out whoever is
    /// logged in to one it no longer has, or to a registered one that is there
    /// no more, as the configuration has its name now.
    fn note_config_accounts(&self, now: HashSet<String>) {
        let gone: Vec<String> = {
            let mut known = self.config_accounts.write();
            let gone: Vec<String> = known.now.difference(&now).cloned().collect();
            if !gone.is_empty() {
                known.removals += 1;
                let nth = known.removals;
                known.removed.extend(gone.iter().map(|a| (a.clone(), nth)));
            }
            known.now = now;
            gone
        };
        for account in &gone {
            tracing::info!(event = "account.removed", %account, "account is no longer in the configuration");
            // (Not those of a registered account of the same name, which is
            // back now.)
            self.revoke_web_tokens_of(account, crate::account::AccountKey::default());
        }
        self.logout_local_users(|d| d.login().is_some_and(|l| self.login_ended(&l)));
    }

    /// How often accounts were taken out of the configuration: the `began`
    /// of a login that starts now, for [`Self::config_login_ended`].
    pub(crate) fn config_removals(&self) -> u64 {
        self.config_accounts.read().removals
    }

    /// Whether a login to `account` that `began` then was one to an account
    /// that has been taken out of the configuration since. `key`: which
    /// one of the name was logged in to, or a registered one (those of the
    /// configuration all have the default).
    pub(crate) fn config_login_ended(
        &self,
        account: &str,
        key: Option<crate::account::AccountKey>,
        began: u64,
    ) -> bool {
        self.config_accounts
            .read()
            .removed
            .get(&self.fold(account))
            .is_some_and(|&nth| nth > began)
            && self.accounts.info(account).is_none_or(|i| {
                i.key == crate::account::AccountKey::default() || Some(i.key) != key
            })
    }

    /// Whether the registered account `key` that a login to `account` was to
    /// is there no more: deleted, not verified any more, or another one has
    /// its name.
    pub(crate) fn registered_login_ended(
        &self,
        account: &str,
        key: Option<crate::account::AccountKey>,
    ) -> bool {
        // Those of the configuration all have the default.
        let Some(key) = key.filter(|&k| k != crate::account::AccountKey::default()) else {
            return false;
        };
        let now = self.accounts.info(account);
        !now.is_some_and(|now| now.verified && now.key == key)
    }

    /// Load persisted self-registered accounts into the live store (no-op
    /// without a persistence backend), and forget what is left of those that
    /// are gone. Existing names are left untouched.
    pub fn restore_persisted_accounts(&self) -> usize {
        let (count, all_known) = {
            let _io = self.account_io.lock();
            let (records, all_known) = self.stored_accounts();
            let count = records.len();
            for record in records {
                self.accounts.restore_record(record);
            }
            (count, all_known)
        };
        if all_known {
            self.forget_channels_of_gone_accounts();
        }
        count
    }

    /// The persisted accounts (none without a persistence backend), and
    /// whether those are all: one that cannot be read is not a deleted one.
    ///
    /// The caller holds the save lock until the accounts are in the store: a
    /// pending row delete cannot commit (and clear its marker) between
    /// reading the row and checking the marker.
    fn stored_accounts(&self) -> (Vec<crate::account::AccountRecord>, bool) {
        let Some(store) = self.chanreg.get() else {
            return (Vec::new(), true);
        };
        let (mut records, failed) = store.load_accounts();
        if let Some(err) = &failed {
            tracing::error!(event = "account.load_failed", %err, loaded = records.len(),
                "not all stored accounts could be read; the others are missing");
        }
        // A network drop whose row delete is still pending stays dropped (a
        // later registration of the name is restored).
        records.retain(|record| !self.drop_pending(record));
        (records, failed.is_none())
    }

    /// Whether the network dropped the account that `record` is of, and its
    /// stored row is still waiting to be deleted.
    fn drop_pending(&self, record: &crate::account::AccountRecord) -> bool {
        self.pending_account_deletes
            .get(&self.fold(&record.display))
            .is_some_and(|gone| record.is_of(gone.id, gone.created_ms))
    }

    /// Persist an account's current record (no-op without a backend, or for
    /// a config-seeded account). Returns `false` only when a configured
    /// store failed to write it.
    pub fn persist_account(&self, name: &str) -> bool {
        let _io = self.account_io.lock();
        self.persist_account_held(name)
    }

    /// The account save lock (see [`Server::persist_account_held`]): held
    /// across a change, its save and its rollback, the change is never seen
    /// by a link burst before it is stored.
    pub fn account_io_guard(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.account_io.lock()
    }

    /// [`Server::persist_account`] for a caller that holds
    /// [`Server::account_io_guard`].
    pub fn persist_account_held(&self, name: &str) -> bool {
        let Some(store) = self.chanreg.get() else {
            return true;
        };
        // A record that vanished meanwhile (a concurrent REHASH or drop)
        // was not written: the caller must not report it as saved.
        match self.accounts.record(name) {
            Some(record) => store.upsert_account(&self.fold(name), &record),
            None => false,
        }
    }

    /// [`Server::persist_account_held`] for a change the caller made to one
    /// registration: `None` (nothing written) when the record no longer
    /// shows that change (`holds` is false: a linked server's replacement
    /// or newer record won meanwhile, since it changes memory before it
    /// takes the save lock), else whether the write succeeded.
    pub fn persist_account_held_if(
        &self,
        name: &str,
        holds: impl FnOnce(&crate::account::AccountRecord) -> bool,
    ) -> Option<bool> {
        let record = self.accounts.record(name)?;
        if !holds(&record) {
            return None;
        }
        Some(
            self.chanreg
                .get()
                .is_none_or(|store| store.upsert_account(&self.fold(name), &record)),
        )
    }

    /// Revoke the upload tokens of the one account `key` of the name `account`,
    /// never those of a later one under the same name.
    pub fn revoke_web_tokens_of(&self, account: &str, key: crate::account::AccountKey) {
        self.web_tokens
            .revoke_registration(&self.fold(account), key, |a| self.fold(a));
    }

    /// Persist an account's current record only if it is still the
    /// account `key` and still holds the login token
    /// `token_hash`: what is saved is what the caller is about to hand out.
    pub fn persist_account_holding(
        &self,
        name: &str,
        key: crate::account::AccountKey,
        token_hash: &str,
    ) -> bool {
        let _io = self.account_io.lock();
        self.persist_account_holding_held(name, key, token_hash)
    }

    /// [`Server::persist_account_holding`] for a caller that holds
    /// [`Server::account_io_guard`].
    pub fn persist_account_holding_held(
        &self,
        name: &str,
        key: crate::account::AccountKey,
        token_hash: &str,
    ) -> bool {
        let Some(record) = self.accounts.record(name) else {
            return false;
        };
        if record.key() != key || !record.login_tokens.iter().any(|t| t.hash == token_hash) {
            return false;
        }
        match self.chanreg.get() {
            // `drop_account` removes the account and deletes its row under
            // the same lock: the registration checked above is still live,
            // so a row that is missing (its first save failed) may be
            // written again here without undoing a drop.
            Some(store) => {
                let folded = self.fold(name);
                store.update_existing_account(&folded, &record)
                    || store.upsert_account(&folded, &record)
            }
            None => true,
        }
    }

    /// Persist a self-managed account and announce its new state to the
    /// network (`SACCT`). Call after every change. Returns `false` when the
    /// configured store failed to write it (the change is still announced).
    pub fn sync_account(&self, name: &str) -> bool {
        let persisted = self.persist_account(name);
        self.announce_account(name);
        persisted
    }

    /// Announce an account's current record to the network (`SACCT`).
    pub fn announce_account(&self, name: &str) {
        if self.links.is_empty() {
            return;
        }
        // Read under the save lock: a change still being stored (and maybe
        // rolled back) is not announced before it is settled.
        let record = {
            let _io = self.account_io.lock();
            self.accounts.record(name)
        };
        if let Some(record) = record {
            let msg = crate::s2s::LinkMessage::AccountSync {
                account: record.display.clone(),
                updated_ms: record.updated_ms,
                fields: record.encode_fields(),
            };
            self.propagate_to_links(&msg.to_line());
        }
    }

    /// Apply a peer's `SACCT` (last writer wins; config-seeded accounts are
    /// never overwritten). Returns whether it changed anything (and should be
    /// forwarded).
    pub fn apply_remote_account(&self, account: &str, updated_ms: u64, fields: &str) -> bool {
        let Some(record) =
            crate::account::AccountRecord::decode_fields(account, updated_ms, fields)
        else {
            return false;
        };
        let extensions = crate::account::AccountRecord::carries_extensions(fields);
        let login_tokens = crate::account::AccountRecord::carries_login_tokens(fields);
        let current = self.accounts.record(account);
        // A late copy of a registration the network dropped (its row delete
        // still pending here) does not bring it back; a newer registration
        // of the name does.
        if current.is_none() && self.drop_pending(&record) {
            return false;
        }
        let before = current.as_ref().map(Credentials::of);
        let profile_before = self.accounts.profile(account);
        // A newer record that drops a credential ends the upload tokens
        // before it takes effect, so no upload slips in between.
        if let (Some(current), Some(before)) = (&current, &before)
            && current.updated_ms < record.updated_ms
        {
            let mut incoming = Credentials::of(&record);
            if !extensions {
                incoming.passkeys.clone_from(&before.passkeys);
            }
            if before.lost_any(&incoming) {
                self.revoke_web_tokens(account);
            }
        }
        if !self
            .accounts
            .apply_record_with(record, extensions, login_tokens)
        {
            return false;
        }
        // A credential the peer removed or replaced takes the upload tokens
        // this server issued with it along, as it does on the server where
        // the change was made (a passkey rename keeps them).
        // A merged token generation bump does the same, also when it came
        // with a record older than ours: the peer invalidated credentials
        // (password change, certificate or passkey removal) and this server
        // must not keep honouring what was issued before that.
        let key_before = current.as_ref().map(|r| r.key());
        let gen_before = current.as_ref().map(|r| r.tokens_gen);
        let reset_before = current.as_ref().map(|r| r.reset_ms);
        // It went to the central login or came back: what was issued to whoever
        // logged in the other way ends here as well.
        let external_before = current.as_ref().map(|r| r.external == Some(true));
        let after = self.accounts.record(account);
        let external_after = after.as_ref().map(|r| r.external == Some(true));
        let handed_over = external_before.is_some() && external_before != external_after;
        let gen_after = after.as_ref().map(|r| r.tokens_gen);
        let reset_after = after.as_ref().map(|r| r.reset_ms);
        let after = after.map(|r| Credentials::of(&r));
        let lost = matches!((&before, &after), (Some(b), Some(a)) if b.lost_any(a));
        let invalidated = matches!((gen_before, gen_after), (Some(b), Some(a)) if a > b);
        if lost || invalidated || handed_over {
            self.revoke_web_tokens(account);
        }
        self.announce_remote_profile(account, &profile_before);
        self.persist_account(account);
        // If it is another account now, the channels of ours go with it.
        self.forget_channels_of_gone_account(&self.fold(account));
        // Sessions logged in to an account that is no longer usable (e.g. it
        // was replaced by an unverified registration) are logged out, or
        // when another account has the name now, with what goes by the name
        // (its channels, say). So are those of an account whose password was
        // reset.
        let reset = matches!((reset_before, reset_after), (Some(b), Some(a)) if a > b);
        let goes_on = self
            .accounts
            .info(account)
            .is_some_and(|now| now.verified && key_before.is_none_or(|before| before == now.key));
        if reset || !goes_on {
            self.logout_ended_sessions(account, key_before.filter(|_| reset));
        }
        true
    }

    /// The profile of `account` changed: tell those who see its users on
    /// linked servers and subscribed to the keys.
    pub(crate) fn announce_remote_profile(
        &self,
        account: &str,
        before: &std::collections::BTreeMap<String, String>,
    ) {
        let after = self.accounts.profile(account);
        if *before == after {
            return;
        }
        let folded = self.fold(account);
        let users: Vec<(String, String)> = self
            .remote_users
            .iter()
            .filter(|u| u.account.as_deref().is_some_and(|a| self.fold(a) == folded))
            .map(|u| (u.uid.clone(), u.nick.clone()))
            .collect();
        for (uid, nick) in users {
            self.announce_remote_user_profile(&uid, &nick, before, &after);
        }
    }

    /// The profile of one user on a linked server is `after`, no longer
    /// `before`: tell those who see them about each key that differs.
    fn announce_remote_user_profile(
        &self,
        uid: &str,
        nick: &str,
        before: &std::collections::BTreeMap<String, String>,
        after: &std::collections::BTreeMap<String, String>,
    ) {
        for key in crate::command::profile::KEYS {
            let new = after.get(*key);
            if before.get(*key) != new {
                let channels = self.remote_membership_channels(uid);
                let new = new.map(String::as_str);
                crate::metadata::announce_remote_user(self, channels, nick, key, new);
            }
        }
    }

    /// Revoke every web (upload) token of `account`: after a credential
    /// change, a token issued before it no longer speaks for the account.
    pub fn revoke_web_tokens(&self, account: &str) {
        self.web_tokens
            .revoke_account(&self.fold(account), |a| self.fold(a));
    }

    /// Revoke one login token of `account` (or all of them with `None`), on
    /// every server, for the account `key`. `None`
    /// when the account is another registration; else whether its stored
    /// state agrees: the record is written even when nothing was removed in
    /// memory, so a retry after a failed write still makes it durable.
    pub fn revoke_login_tokens(
        &self,
        account: &str,
        token: Option<&str>,
        key: crate::account::AccountKey,
    ) -> Option<bool> {
        self.accounts
            .revoke_login_tokens(account, token, key)
            .ok()?;
        // Ending every login token starts a new token generation, which
        // linked servers read as a credential change and end their upload
        // tokens for: this server does the same, so the account is in the
        // same state everywhere ("log out everywhere").
        if token.is_none() {
            self.revoke_web_tokens(account);
        }
        let persisted = self.persist_account(account);
        // Announced either way: the revocation marker (or the new floor)
        // must reach servers that hold a copy of the token.
        self.announce_account(account);
        Some(persisted)
    }

    /// Delete a self-managed account and everything tied to it: channel
    /// registrations it founded, its read markers and the direct messages it
    /// authored; local sessions logged in to it are logged out. With
    /// `propagate` the network is told (`SACCTDEL`). `older_than` guards an
    /// S2S drop against undoing a newer re-registration.
    pub fn drop_account(&self, name: &str, older_than: Option<u64>, propagate: bool) -> bool {
        self.drop_account_outcome(name, older_than, propagate) == AccountDrop::Dropped
    }

    /// [`Server::drop_account`], saying why a drop did not happen: an S2S
    /// drop that is valid but failed to be stored here still goes on to the
    /// rest of the network (this server keeps its copy and logs the error).
    pub fn drop_account_outcome(
        &self,
        name: &str,
        older_than: Option<u64>,
        propagate: bool,
    ) -> AccountDrop {
        self.drop_account_inner(name, older_than, |_| true, propagate)
    }

    /// Apply a drop from a linked server. `of`: when the account it is about
    /// was registered, and its id; another one of that name stays. (Servers
    /// before 1.17 do not say.)
    pub fn drop_remote_account(
        &self,
        name: &str,
        older_than: u64,
        of: Option<(u64, Option<u64>)>,
    ) -> AccountDrop {
        let meant = |record: &crate::account::AccountRecord| {
            of.is_none_or(|(created_ms, id)| record.is_of(id, created_ms))
        };
        self.drop_account_inner(name, Some(older_than), meant, false)
    }

    /// A self-service drop ([`Server::drop_account`], propagated): with
    /// `checked`, only while the account still has the registration and
    /// password the user gave.
    pub fn drop_account_checked(
        &self,
        name: &str,
        checked: Option<&crate::account::CheckedPassword>,
    ) -> AccountDrop {
        self.drop_account_if(name, |r| checked.is_none_or(|c| c.holds(r)))
    }

    /// [`Server::drop_account`], propagated, only if the account of that name
    /// is still one that is `meant`.
    pub(crate) fn drop_account_if(
        &self,
        name: &str,
        meant: impl Fn(&crate::account::AccountRecord) -> bool,
    ) -> AccountDrop {
        self.drop_account_inner(name, None, meant, true)
    }

    fn drop_account_inner(
        &self,
        name: &str,
        older_than: Option<u64>,
        meant: impl Fn(&crate::account::AccountRecord) -> bool,
        propagate: bool,
    ) -> AccountDrop {
        let mut outcome = AccountDrop::Dropped;
        let (of, key);
        let folded = self.fold(name);
        let updated_ms = self
            .accounts
            .record(name)
            .map_or(0, |r| r.updated_ms)
            .max(now_millis());
        {
            // Removed and deleted under the save lock: a save that read the
            // record before finishes first, one after finds it gone.
            let _io = self.account_io.lock();
            // The record as removed (under its entry lock), so a failed
            // delete restores exactly that one.
            let Some(record) = self.accounts.take_managed_if(name, older_than, meant) else {
                return AccountDrop::Refused;
            };
            (of, key) = ((record.created_ms, record.id), record.key());
            // Only a deletion that is stored counts: otherwise the account
            // (with its login tokens) would come back at the next start.
            // It stays, and the drop can be retried.
            if let Some(store) = self.chanreg.get()
                && store.delete_account(&folded).is_err()
            {
                if older_than.is_none() {
                    // A local drop is answered: the account stays, and the
                    // user can try again. Not over a registration made
                    // meanwhile (`or_insert`).
                    self.accounts.restore_record(record);
                    tracing::warn!(account = %name, "account drop not stored; the account stays here");
                    return AccountDrop::StoreFailed;
                }
                // The network dropped it: it stays dropped here (no login,
                // no burst), and the row is deleted once the store works.
                self.pending_account_deletes.insert(folded.clone(), record);
                tracing::warn!(account = %name, "account drop not stored yet; retrying");
                outcome = AccountDrop::Pending;
            }
        }
        self.web_tokens.revoke_account(&folded, |a| self.fold(a));
        let founded: Vec<String> = self
            .registered_channels
            .iter()
            .filter(|r| self.fold(&r.founder) == folded)
            .map(|r| r.key().clone())
            .collect();
        for channel in founded {
            self.drop_channel_registration(&channel);
        }
        // Nor does it stay on an access list, for whoever registers the
        // name next.
        let listed: Vec<String> = self
            .registered_channels
            .iter()
            .filter(|r| r.access.iter().any(|a| self.fold(&a.account) == folded))
            .map(|r| r.key().clone())
            .collect();
        for channel in listed {
            self.update_registration(&channel, |r| {
                r.access.retain(|a| self.fold(&a.account) != folded);
            });
        }
        self.read_markers.remove(&format!("a\0{folded}"));
        self.forget_channels_of_gone_account(&folded);
        self.history.erase_account_dms(name);
        if let Some(host) = self.filehost.get().cloned() {
            let account = folded.clone();
            tokio::spawn(async move {
                host.purge_account(&account).await;
            });
        }
        for (device, clock) in self.keys.forget_account(&folded) {
            if let Some(store) = self.chanreg.get() {
                store.save_device(&folded, &device, None, clock);
            }
            self.forget_device_mail(&folded, &device);
        }
        self.announce_device_changes();
        // Log sessions out first, then remove push subscriptions under the
        // subscription lock: a concurrent WEBPUSH REGISTER either finished
        // before (and is removed here) or sees the pending logout.
        #[cfg(test)]
        self.race_hook.call_outer("dropped");
        self.logout_ended_sessions(name, Some(key));
        {
            let _guard = self.webpush.lock();
            self.webpush.forget_account(&folded);
            if let Some(store) = self.chanreg.get()
                && let Err(err) = store.delete_push(&folded, None, None)
            {
                tracing::warn!(%err, account = %folded, "webpush: deleting push subscriptions failed");
            }
        }
        tracing::info!(event = "account.dropped", account = %name, "account deleted");
        if propagate && !self.links.is_empty() {
            let msg = crate::s2s::LinkMessage::AccountDrop {
                account: name.to_owned(),
                updated_ms,
                of: Some(of),
            };
            self.propagate_to_links(&msg.to_line());
        }
        outcome
    }

    /// Delete the stored rows of network account drops that could not be
    /// deleted when they arrived (housekeeping). Only the dropped
    /// registration's row: a registration of the name made since is kept.
    /// Returns how many are still pending.
    pub fn retry_account_deletes(&self) -> usize {
        let Some(store) = self.chanreg.get() else {
            self.pending_account_deletes.clear();
            return 0;
        };
        let pending: Vec<(String, crate::account::AccountKey)> = self
            .pending_account_deletes
            .iter()
            .map(|e| (e.key().clone(), e.value().key()))
            .collect();
        for (folded, key) in pending {
            let _io = self.account_io.lock();
            if store.delete_account_of(&folded, key).is_ok() {
                self.pending_account_deletes
                    .remove_if(&folded, |_, gone| gone.key() == key);
            }
        }
        self.pending_account_deletes.len()
    }

    /// Log out every local session logged in to `account` (each on its own
    /// connection task, through the ordinary account-change path).
    pub fn logout_local_sessions(&self, account: &str) {
        self.logout_local_sessions_if(account, |_| true);
    }

    /// Log out the local sessions of the account name `account` whose login no
    /// longer counts: those of the account `ended`, and those that are not of
    /// a verified account that has the name now. That is looked up for each
    /// session, as yet another account may take the name meanwhile, and its
    /// sessions go on.
    pub(crate) fn logout_ended_sessions(
        &self,
        account: &str,
        ended: Option<crate::account::AccountKey>,
    ) {
        self.logout_local_sessions_if(account, |login| {
            ended.is_some_and(|ended| login == Some(ended))
                || !self
                    .accounts
                    .info(account)
                    .is_some_and(|now| now.verified && login == Some(now.key))
        });
    }

    /// [`Self::logout_local_sessions`], only of those for which `which` holds,
    /// given the account that they logged in to.
    fn logout_local_sessions_if(
        &self,
        account: &str,
        which: impl Fn(Option<crate::account::AccountKey>) -> bool,
    ) {
        let folded = self.fold(account);
        self.logout_local_users(|data| {
            let name = data.account.as_deref();
            name.is_some_and(|a| self.fold(a) == folded) && which(data.account_key)
        });
    }

    /// Log out every local user whose data `ended` picks. An always-on user
    /// without a connection has no task to do it, and is there for the
    /// account only: that session ends.
    fn logout_local_users(&self, ended: impl Fn(&ClientData) -> bool) {
        // (Collected first: ending a session takes it out of the map.)
        let users: Vec<Arc<ClientEntry>> = self
            .by_id
            .iter()
            .filter(|e| ended(&e.data.lock()))
            .map(|e| e.clone())
            .collect();
        for user in users {
            if user.force_logout_if(&ended)
                && user.live_connections() == 0
                && user.detached_since().is_some()
            {
                self.teardown_user(&user, "Logged out");
            }
        }
    }

    /// Remove self-registered accounts whose verification lapsed (run
    /// periodically). Returns how many were removed.
    pub fn expire_unverified_accounts(&self) -> usize {
        let now = now_millis();
        let expired = self.accounts.expired_unverified(now);
        let mut count = 0;
        for name in expired {
            // (By its turn the name may be another account's.)
            let dropped = self.drop_account_if(&name, |r| r.registration_lapsed(now));
            if dropped == AccountDrop::Dropped {
                count += 1;
            }
        }
        count
    }

    /// [`crate::mask::matches_user`] with this network's casemapping.
    #[must_use]
    pub fn user_matches(&self, mask: &str, hostmask: &str) -> bool {
        crate::mask::matches_user(mask, hostmask, self.info.casemapping)
    }

    /// Register a new connection from `ip`, enforcing a per-source maximum
    /// (an IPv4 address or an IPv6 /64). Returns
    /// `false` (and counts nothing) if the source is already at the limit.
    pub fn try_add_connection(&self, ip: IpAddr, max_per_ip: u32) -> bool {
        // IPv6 is counted per /64: one subscriber's prefix is one source.
        let ip = crate::authlimit::source_key(ip);
        let mut count = self.ip_conns.entry(ip).or_insert(0);
        if *count >= max_per_ip {
            return false;
        }
        *count += 1;
        true
    }

    /// Drop a connection from the per-IP count.
    pub fn remove_connection(&self, ip: IpAddr) {
        let ip = crate::authlimit::source_key(ip);
        if let Some(mut count) = self.ip_conns.get_mut(&ip) {
            *count = count.saturating_sub(1);
        }
        self.ip_conns.remove_if(&ip, |_, &v| v == 0);
    }

    /// Whether `name` is a channel this server accepts (its prefix is one of
    /// the configured `CHANTYPES`). The single authority for "is this target
    /// a channel?" in command handling.
    #[must_use]
    pub fn is_channel(&self, name: &str) -> bool {
        crate::casemap::is_valid_channel_with(name, &self.info.chantypes)
            // Registered before 1.8 refused invisible characters in names:
            // still reachable, so its founder can join and RENAME it.
            || (crate::casemap::is_valid_legacy_channel_with(name, &self.info.chantypes)
                && self.registered_channels.contains_key(&self.fold(name)))
    }

    /// Fold a name to its registry key form.
    #[must_use]
    pub fn fold(&self, name: &str) -> String {
        self.info.casemapping.fold(name)
    }

    /// Allocate a fresh, unique client id.
    pub fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Number of clients currently tracked (registered or registering).
    #[must_use]
    pub fn client_count(&self) -> usize {
        self.clients.len()
    }

    /// Number of channels currently in existence.
    #[must_use]
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    /// Number of local IRC operators (umode `+o`), for LUSERS/STATS.
    #[must_use]
    pub fn oper_count(&self) -> usize {
        self.clients
            .iter()
            .filter(|c| {
                let d = c.data.lock();
                d.registered && d.oper
            })
            .count()
    }

    /// Number of live connections that have not completed registration
    /// (`RPL_LUSERUNKNOWN`). Derived from the per-IP connection ledger, which
    /// tracks every accepted client socket from accept to disconnect.
    #[must_use]
    pub fn unknown_count(&self) -> usize {
        let conns: usize = self.ip_conns.iter().map(|e| *e.value() as usize).sum();
        let registered = self
            .clients
            .iter()
            .filter(|c| c.data.lock().registered)
            .count();
        conns.saturating_sub(registered)
    }

    /// Number of registered local users (connections still registering are
    /// "unknown", not users).
    #[must_use]
    pub fn registered_count(&self) -> usize {
        self.clients
            .iter()
            .filter(|c| c.data.lock().registered)
            .count()
    }

    /// Record the current local and global user counts and return the
    /// highest of each seen so far (LUSERS `max`).
    pub fn user_peaks(&self, local: usize, global: usize) -> (usize, usize) {
        let (l, g) = &self.user_peaks;
        (
            l.fetch_max(local, Ordering::Relaxed).max(local),
            g.fetch_max(global, Ordering::Relaxed).max(global),
        )
    }

    /// Number of users on linked servers, for LUSERS global counts.
    #[must_use]
    pub fn remote_user_count(&self) -> usize {
        self.remote_users.len()
    }

    /// Number of directly-linked peer servers.
    #[must_use]
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    /// Number of known servers beyond the direct peers (multi-hop topology).
    #[must_use]
    pub fn remote_server_count(&self) -> usize {
        self.remote_servers.len()
    }

    /// Snapshot of the directly-linked peers, for LINKS/LUSERS.
    #[must_use]
    pub fn links_snapshot(&self) -> Vec<LinkHandle> {
        self.links.iter().map(|e| e.value().clone()).collect()
    }

    /// Number of registered clients with umode `+i` (invisible), for LUSERS.
    #[must_use]
    pub fn invisible_count(&self) -> usize {
        self.clients
            .iter()
            .filter(|c| {
                let d = c.data.lock();
                d.registered && d.invisible
            })
            .count()
    }

    /// Fan `bytes` out to every local client with umode `+w` (WALLOPS).
    pub fn wallops(&self, bytes: &Bytes) {
        for entry in self.clients.iter() {
            if entry.data.lock().wallops {
                entry.send(bytes.clone());
            }
        }
    }

    // --------------------------------------------------------- read-marker ---

    /// The read-marker owner key for a client: the account when logged in (so
    /// markers are shared across that user's connections), else the folded
    /// nick. The `a`/`n` prefix keeps the two namespaces from colliding.
    #[must_use]
    pub fn read_marker_owner(&self, entry: &ClientEntry) -> String {
        let d = entry.data.lock();
        match &d.account {
            Some(account) => format!("a\0{}", self.fold(account)),
            None => format!("n\0{}", self.fold(&d.nick)),
        }
    }

    /// The stored read marker for `owner` on `folded_target`, if any.
    #[must_use]
    pub fn read_marker_get(&self, owner: &str, folded_target: &str) -> Option<u64> {
        self.read_markers.get(owner)?.get(folded_target).copied()
    }

    /// Advance the read marker (markers only move forward — an older timestamp
    /// leaves the stored one untouched). Returns the effective marker.
    ///
    /// Nothing was read in the future, so a later time counts as now, give or
    /// take what the clock of a linked server (the time of its messages) may
    /// be ahead. An owner has at most [`MAX_READ_MARKERS`]; beyond that the
    /// oldest one goes.
    pub fn read_marker_advance(&self, owner: &str, folded_target: &str, time_ms: u64) -> u64 {
        let time_ms = time_ms.min(now_millis() + MARKER_TOLERANCE_MS);
        let mut markers = self.read_markers.entry(owner.to_owned()).or_default();
        if let Some(slot) = markers.get_mut(folded_target) {
            *slot = (*slot).max(time_ms);
            return *slot;
        }
        if markers.len() >= MAX_READ_MARKERS
            && let Some(oldest) = markers
                .iter()
                .min_by_key(|(_, time)| **time)
                .map(|(target, _)| target.clone())
        {
            markers.remove(&oldest);
        }
        markers.insert(folded_target.to_owned(), time_ms);
        time_ms
    }

    /// A user without an account keeps its read markers through a nick change.
    pub fn read_marker_rename(&self, old_folded: &str, new_folded: &str) {
        if old_folded != new_folded
            && let Some((_, markers)) = self.read_markers.remove(&format!("n\0{old_folded}"))
        {
            self.read_markers
                .insert(format!("n\0{new_folded}"), markers);
        }
    }

    // ------------------------------------------------------------- MONITOR ---

    /// Register `watcher_id` as monitoring `folded` (target nick).
    pub fn monitor_watch(&self, folded: &str, watcher_id: u64) {
        self.monitors
            .entry(folded.to_owned())
            .or_default()
            .insert(watcher_id);
    }

    /// Stop `watcher_id` monitoring `folded`; drop the entry if now unwatched.
    pub fn monitor_unwatch(&self, folded: &str, watcher_id: u64) {
        if let Some(mut set) = self.monitors.get_mut(folded) {
            set.remove(&watcher_id);
            if set.is_empty() {
                drop(set);
                self.monitors.remove(folded);
            }
        }
    }

    /// Notify every watcher of `folded` that the nick came online (`RPL_MONONLINE`
    /// with `mask`) or went offline (`RPL_MONOFFLINE` with `payload`).
    fn notify_monitors(&self, folded: &str, code: u16, payload: &str) {
        let Some(watchers) = self.monitors.get(folded).map(|s| s.clone()) else {
            return;
        };
        for id in watchers {
            if let Some(w) = self.by_id.get(&id) {
                let wnick = w.nick();
                w.send(
                    Line::server(&self.info.name)
                        .code(code)
                        .param(&wnick)
                        .trailing(payload)
                        .build(),
                );
            }
        }
    }

    /// Deliver `event` to clients monitoring `folded` that negotiated
    /// `extended-monitor` plus `required`, skipping ids in `already` (they were
    /// reached via a shared channel). IRCv3 extended-monitor: watchers see
    /// AWAY/ACCOUNT/SETNAME/CHGHOST changes for monitored nicks.
    pub fn notify_extended_monitors(
        &self,
        folded: &str,
        event: &crate::deliver::Event,
        required: crate::cap::Cap,
        already: &HashSet<u64>,
    ) {
        let Some(watchers) = self.monitors.get(folded).map(|s| s.clone()) else {
            return;
        };
        for id in watchers {
            if already.contains(&id) {
                continue;
            }
            if let Some(watcher) = self.by_id.get(&id) {
                let caps = watcher.caps();
                if caps.has(crate::cap::Cap::ExtendedMonitor) && caps.has(required) {
                    crate::deliver::to_client(&watcher, event);
                }
            }
        }
    }

    /// Announce that `nick` (with hostmask `mask`) is now online to its watchers.
    /// Those who get metadata learn the user's subscribed keys with it.
    pub fn monitor_online(&self, nick: &str, mask: &str) {
        let folded = self.fold(nick);
        self.notify_monitors(&folded, crate::numeric::RPL_MONONLINE, mask);
        for watcher in self.monitor_watchers(&folded) {
            if !watcher.caps().metadata() {
                continue;
            }
            let (watcher_nick, subs) = {
                let data = watcher.data.lock();
                (data.nick.clone(), data.metadata_subs.clone())
            };
            for conn in watcher.connections() {
                crate::metadata::push_sync(self, &conn, &watcher_nick, nick, None, || {
                    crate::metadata::user_rows(self, &folded, &subs)
                });
            }
        }
    }

    /// The local users who monitor `folded`.
    pub(crate) fn monitor_watchers(&self, folded: &str) -> Vec<Arc<ClientEntry>> {
        let watchers = self.monitors.get(folded).map(|s| s.clone());
        watchers
            .into_iter()
            .flatten()
            .filter_map(|id| self.client_by_id(id))
            .collect()
    }

    /// [`Server::monitor_online`] for a full `nick!user@host` mask.
    fn monitor_online_mask(&self, mask: &str) {
        let nick = mask.split('!').next().unwrap_or(mask);
        self.monitor_online(nick, mask);
    }

    /// Announce that `nick` went offline to its watchers.
    pub fn monitor_offline(&self, nick: &str) {
        self.notify_monitors(&self.fold(nick), crate::numeric::RPL_MONOFFLINE, nick);
    }

    /// The `nick!user@host` of whoever holds this (folded) nick anywhere on the
    /// network — local or on a linked server — or `None` if nobody does.
    /// Presence (MONITOR, ISON) is network-wide, not per-server.
    #[must_use]
    pub fn presence_mask(&self, folded_nick: &str) -> Option<String> {
        self.find_client(folded_nick)
            .map(|c| c.hostmask())
            .or_else(|| self.find_remote_user(folded_nick).map(|u| u.hostmask()))
    }

    /// Look up a local client by its stable id.
    #[must_use]
    pub fn client_by_id(&self, id: u64) -> Option<Arc<ClientEntry>> {
        self.by_id.get(&id).map(|c| c.clone())
    }

    /// The user a live connection serves, and that connection, by the
    /// connection's id: a user's own connection or (multiclient) an attached
    /// device, which keeps its id after the first connection closes.
    #[must_use]
    pub fn connection_by_id(&self, id: u64) -> Option<(Arc<ClientEntry>, Arc<ClientEntry>)> {
        if let Some(user) = self.client_by_id(id)
            && user.primary_alive.load(Ordering::SeqCst)
        {
            return Some((user.clone(), user));
        }
        self.by_id.iter().find_map(|user| {
            let conn = user.attached.lock().iter().find(|c| c.id == id).cloned()?;
            Some((user.clone(), conn))
        })
    }

    /// Close the live connection `id` only (see
    /// [`Server::connection_by_id`]): the user stays through any other
    /// device. The user's nick, or `None` when no such connection is open.
    pub fn close_connection(&self, id: u64, reason: &str) -> Option<String> {
        let (user, conn) = self.connection_by_id(id)?;
        if Arc::ptr_eq(&user, &conn) {
            if !user.close_primary(reason) {
                return None;
            }
        } else {
            conn.signal_kill(reason);
        }
        Some(user.nick())
    }

    /// Look up a client by (already-folded) nickname.
    #[must_use]
    pub fn find_client(&self, folded_nick: &str) -> Option<Arc<ClientEntry>> {
        self.clients.get(folded_nick).map(|r| r.clone())
    }

    /// Look up a channel by (already-folded) name.
    #[must_use]
    pub fn find_channel(&self, folded_name: &str) -> Option<Arc<ChannelEntry>> {
        self.channels.get(folded_name).map(|r| r.clone())
    }

    /// A snapshot of all channels (for `LIST`).
    #[must_use]
    pub fn channels_snapshot(&self) -> Vec<Arc<ChannelEntry>> {
        self.channels.iter().map(|r| r.value().clone()).collect()
    }

    /// A snapshot of all local clients (for mask-based `WHO`).
    #[must_use]
    pub fn clients_snapshot(&self) -> Vec<Arc<ClientEntry>> {
        self.clients.iter().map(|r| r.value().clone()).collect()
    }

    /// A snapshot of all users on linked servers (for mask-based `WHO`).
    #[must_use]
    pub fn remote_users_snapshot(&self) -> Vec<RemoteUser> {
        self.remote_users
            .iter()
            .map(|r| r.value().clone())
            .collect()
    }

    /// Atomically claim `folded` for `entry`. Returns `false` if already taken
    /// by a *different* client.
    pub fn claim_nick(&self, folded: &str, entry: &Arc<ClientEntry>) -> bool {
        // A nick held by a remote (linked) user counts as in use, so a local
        // user cannot create a fresh cross-server collision.
        if self.remote_users.contains_key(folded) {
            return false;
        }
        match self.clients.entry(folded.to_owned()) {
            Entry::Occupied(o) => o.get().id == entry.id,
            Entry::Vacant(v) => {
                v.insert(entry.clone());
                // Index by stable id (idempotent across nick changes; removed on
                // disconnect) so lookups by id are O(1).
                self.by_id.insert(entry.id, entry.clone());
                true
            }
        }
    }

    /// Release a folded nickname from the registry.
    pub fn release_nick(&self, folded: &str) {
        // Markers of a user without an account belong to that user, not to
        // whoever takes the nick next.
        self.read_markers.remove(&format!("n\0{folded}"));
        self.clients.remove(folded);
    }

    /// Get an existing channel or create it. Returns `(channel, created)`.
    pub fn get_or_create_channel(
        &self,
        folded: &str,
        display_name: &str,
    ) -> (Arc<ChannelEntry>, bool) {
        match self.channels.entry(folded.to_owned()) {
            Entry::Occupied(o) => (o.get().clone(), false),
            Entry::Vacant(v) => {
                let channel = Arc::new(ChannelEntry::new(display_name, self.info.casemapping));
                // A registered channel is re-seeded with its saved topic + modes.
                if let Some(record) = self.registered_channels.get(folded) {
                    seed_from_registration(&channel, &record);
                } else {
                    self.outdate_reaped(folded, &channel);
                    self.history.erase_target(folded);
                }
                v.insert(channel.clone());
                (channel, true)
            }
        }
    }

    /// Begin a JOIN: get-or-create the channel and register an in-flight join in
    /// one atomic step (the `joining` counter is bumped while the shard lock is
    /// held), then return a [`JoinGuard`] that keeps the channel unreapable until
    /// the caller has finished inserting its member. This closes the create/reap
    /// race: a concurrent PART+reap of the last member cannot delete the channel
    /// out from under an in-progress joiner.
    pub fn begin_join(
        self: &Arc<Self>,
        folded: &str,
        display_name: &str,
    ) -> (Arc<ChannelEntry>, bool, JoinGuard) {
        let (channel, created) = match self.channels.entry(folded.to_owned()) {
            Entry::Occupied(o) => {
                let channel = o.get().clone();
                // Bump under the shard lock so reap cannot interleave.
                channel.joining.fetch_add(1, Ordering::AcqRel);
                (channel, false)
            }
            Entry::Vacant(v) => {
                let channel = Arc::new(ChannelEntry::new(display_name, self.info.casemapping));
                if let Some(record) = self.registered_channels.get(folded) {
                    seed_from_registration(&channel, &record);
                } else {
                    self.outdate_reaped(folded, &channel);
                    // A new channel, not the one that used this name before:
                    // its history (persisted rows, or a ring reloaded at
                    // start) belongs to that channel's members, not to
                    // whoever happens to create the name next. Registered
                    // channels keep their history across empty periods.
                    self.history.erase_target(folded);
                }
                channel.joining.fetch_add(1, Ordering::AcqRel);
                v.insert(channel.clone());
                (channel, true)
            }
        };
        let guard = JoinGuard {
            server: self.clone(),
            folded: folded.to_owned(),
            channel: channel.clone(),
        };
        (channel, created, guard)
    }

    /// Drop a channel if it has no local *or* remote members and no join is in
    /// flight (registered channels are still reaped when empty — the
    /// registration record persists). Also forgets the channel's in-memory
    /// history ring so reaped channels do not accumulate rings forever.
    pub fn reap_channel(&self, folded: &str) {
        let linked = !self.links.is_empty();
        let removed = self.channels.remove_if(folded, |_, ch| {
            let d = ch.data.lock();
            let empty = d.members.is_empty()
                && d.remote_members.is_empty()
                && ch.joining.load(Ordering::Acquire) == 0;
            if empty && linked {
                // One step with the removal: whoever creates the next one of
                // that name must find it (see `outdate_reaped`).
                self.reaped.lock().add(Reaped::new(folded, &d));
            }
            empty
        });
        // A registered channel keeps its history ring while it is empty, so
        // `CHATHISTORY` still replays it after the next JOIN (its ring is
        // bounded like any other; the channel list is the operator's).
        if removed.is_some() && !self.is_channel_registered(folded) {
            self.history.forget(folded);
            // Whoever takes the name next starts anew.
            self.bot_lists.forget(self, folded);
        }
    }

    /// A new `channel` is younger than the one of that name before it, even
    /// if that was made in the same second: a server that still has the old
    /// one, or somebody joining it, must not take them for the same.
    fn outdate_reaped(&self, folded: &str, channel: &ChannelEntry) {
        let last = self.reaped.lock().newest(folded);
        if let Some(last) = last {
            let mut d = channel.data.lock();
            d.created_at = d.created_at.max(last.saturating_add(1));
        }
    }

    /// Forget dropped channels no link can bring back any more
    /// (housekeeping).
    pub fn forget_reaped(&self) {
        self.reaped.lock().forget_old();
    }

    /// A user of peer `sid` has joined a channel created at `ts`, of another
    /// age than what we had (created at `before`, 0 if we had none), and not in
    /// a burst, which says all there is to say about it. If ours is older, the
    /// peer is told so: it may have dropped that one and made its own anew.
    ///
    /// If theirs is older, either everybody left
    /// it here while that user's `JOIN` was on its way: then it was never
    /// empty, and we have what it was, which nobody else may know to be
    /// missing here. Or two servers created it at the same time: then it is
    /// the older one's, as new as ours was, unless that one has given it up
    /// for a younger one since. Both ways the peer is told what we have now,
    /// and merges it. Call in the ordered step that added the user.
    pub fn settle_older_channel(&self, sid: &str, channel_name: &str, before: u64, ts: u64) {
        if ts == 0 || before == ts {
            return;
        }
        let Some(link) = self.links.get(sid).map(|l| l.clone()) else {
            return;
        };
        let folded = self.fold(channel_name);
        if link.ts6 || !link.burst_done.load(Ordering::SeqCst) {
            // Two channels in use become one, and our topic stays unless the
            // peer has one set later. The servers behind us gave theirs up, as
            // they see no burst, and so may the peer, if it was set after ours.
            if ts < before
                && !link.ts6
                && let Some(topic) = self.topic_line(&folded)
            {
                self.propagate_to_links(&topic);
            }
            return;
        }
        if before != 0 && before < ts {
            // The peer may have dropped the older one, which we still have.
            if let Some(channel) = self.find_channel(&folded) {
                let state = channel_state(&channel.data.lock());
                for msg in state {
                    link.send(msg.to_line());
                }
            }
            return;
        }
        let reaped = self.reaped.lock().take(&folded, ts);
        let revived = reaped.is_some();
        // The topic goes with the channel it was in, as its modes do. A peer
        // from before 1.17 kept it, so the one set last stays then.
        let gives_up = link.goes_by_topic_ts();
        let given_up = (self.find_channel(&folded))
            .filter(|_| gives_up && before != 0)
            .and_then(|channel| channel.data.lock().topic.clone());
        let (state, late) = reaped.map(|old| (old.state, old.late)).unwrap_or_default();
        let has_topic = (state.iter()).any(|msg| matches!(msg, LinkMessage::Stopic { .. }));
        if given_up.is_some() && !has_topic {
            self.remote_topic(channel_name, "*", "*", 0, "");
        }
        for msg in state {
            match msg {
                crate::s2s::LinkMessage::Stopic {
                    set_by,
                    set_at,
                    text,
                    ..
                } if gives_up => self.remote_topic(channel_name, "*", &set_by, set_at, &text),
                crate::s2s::LinkMessage::Stopic {
                    set_by,
                    set_at,
                    text,
                    ..
                } => {
                    let _ = self.remote_burst_topic(sid, channel_name, &set_by, set_at, &text);
                }
                crate::s2s::LinkMessage::Smode { flags, args, .. } => {
                    self.remote_mode(channel_name, "*", ts, &flags, &args);
                    if crate::crossing::without_defaults(&flags, &args).is_some() {
                        self.leave_defaults_untouched(channel_name);
                    }
                }
                _ => {}
            }
        }
        for change in &late {
            self.make_late_change(sid, channel_name, change);
        }
        if !revived {
            if before == 0 {
                return;
            }
            // Ours was wiped: the other one began with these, too. What
            // became of them there is on its way, or the peer knows it.
            self.remote_mode(channel_name, "*", ts, "+nt", &[]);
            self.leave_defaults_untouched(channel_name);
        }
        let Some(channel) = self.find_channel(&folded) else {
            return;
        };
        let state = channel_state(&channel.data.lock());
        for msg in state {
            let topic_kept = !gives_up && matches!(msg, LinkMessage::Stopic { .. });
            if revived || topic_kept {
                self.propagate_to_links(&msg.to_line());
            } else {
                link.send(msg.to_line());
            }
        }
        if let Some(topic) = given_up {
            self.tell_of_topic_given_up(&channel, &topic);
        }
    }

    /// A peer changed the topic or modes of a channel that was dropped here.
    /// The peer has it like that, so it is to come back like that, if it
    /// lives on elsewhere. Not the status of members: they have left.
    pub fn note_late_change(&self, mut change: LinkMessage) {
        let (folded, ts) = match &mut change {
            LinkMessage::Stopic { channel, ts, .. } => (self.fold(channel), *ts),
            LinkMessage::Smode {
                channel,
                ts,
                source,
                flags,
                args,
            } => {
                if source == "*"
                    && let Some((set, rest)) = crate::crossing::without_defaults(flags, args)
                {
                    (*flags, *args) = (set, rest.to_vec());
                }
                (*flags, *args) = crate::crossing::without_status(flags, args);
                if !flags.contains(|c| !matches!(c, '+' | '-')) {
                    return;
                }
                (self.fold(channel), *ts)
            }
            _ => return,
        };
        if self.find_channel(&folded).is_none() {
            self.reaped.lock().add_late(&folded, ts, change);
        }
    }

    /// Make a change to a channel that came back (see
    /// [`Self::note_late_change`]). What was restated is merged as it would
    /// have been.
    fn make_late_change(&self, sid: &str, channel_name: &str, change: &LinkMessage) {
        match change {
            LinkMessage::Stopic {
                source,
                set_by,
                set_at,
                text,
                ..
            } => {
                if source == "*" {
                    let _ = self.remote_burst_topic(sid, channel_name, set_by, *set_at, text);
                } else {
                    self.remote_topic(channel_name, "*", set_by, *set_at, text);
                }
            }
            LinkMessage::Smode {
                source,
                ts,
                flags,
                args,
                ..
            } => {
                if source == "*" {
                    let _ = self.remote_burst_mode(sid, channel_name, *ts, flags, args);
                } else {
                    self.remote_mode(channel_name, "*", *ts, flags, args);
                }
            }
            _ => {}
        }
    }

    /// `channel` was a younger one and gave up its topic `old`. Servers that
    /// do not do so by themselves (TS6, and those before 1.17) are told what
    /// the topic is now, as a change by this server: they keep the newer one of
    /// two they are only restated.
    fn tell_of_topic_given_up(&self, channel: &ChannelEntry, old: &Topic) {
        let line = {
            let d = channel.data.lock();
            let now = d.topic.as_ref();
            LinkMessage::Stopic {
                ts: d.created_at,
                channel: d.name.clone(),
                source: self.info.name.clone(),
                set_by: now.map_or_else(|| self.info.name.clone(), |t| t.set_by.clone()),
                set_at: (now.map_or(0, |t| t.set_at)).max(old.set_at.saturating_add(1)),
                text: now.map(|t| t.text.clone()).unwrap_or_default(),
            }
            .to_line()
        };
        for link in self.links.iter() {
            if !link.topic_ts.load(Ordering::SeqCst) {
                link.send(line.clone());
            }
        }
    }

    /// The age of its channel that peer `sid` said a topic has, or 0 if that
    /// does not count: see [`LinkHandle::goes_by_topic_ts`].
    pub fn topic_ts(&self, sid: &str, ts: u64) -> u64 {
        let known = self.links.get(sid).is_some_and(|l| l.goes_by_topic_ts());
        if known { ts } else { 0 }
    }

    /// Whether a topic was set in a channel (created at `ts`, 0 if that is not
    /// known: see [`Self::topic_ts`]) that is younger than ours of that name:
    /// it went with that channel, as its modes did.
    pub fn is_of_younger_channel(&self, channel_name: &str, ts: u64) -> bool {
        let ours = self.channel_ts(channel_name);
        ours != 0 && ours < ts
    }

    /// Peer `sid` said something of the topic of a channel created at `ts`. If
    /// ours is older, whatever its topic is now is the peer's, too, once it has
    /// heard of ours: it may have none by then.
    pub fn tell_of_older_topic(&self, sid: &str, channel_name: &str, ts: u64) {
        let knows = (self.links.get(sid)).is_some_and(|l| l.topic_ts.load(Ordering::SeqCst));
        if knows
            && self.is_of_younger_channel(channel_name, ts)
            && let Some(topic) = self.topic_line(channel_name)
        {
            self.send_to_link(sid, topic);
        }
    }

    /// The topic of a channel, if it has one, as we restate it.
    pub fn topic_line(&self, channel_name: &str) -> Option<Bytes> {
        let channel = self.find_channel(&self.fold(channel_name))?;
        let state = channel_state(&channel.data.lock());
        (state.iter())
            .find(|msg| matches!(msg, LinkMessage::Stopic { .. }))
            .map(LinkMessage::to_line)
    }

    /// Peer `sid` says something of a channel created at `ts`, by which ours of
    /// that name may be a younger one: see [`Self::settle_older_channel`].
    /// Call in the ordered step that applies it, before that.
    pub fn give_way_to_older_channel(&self, sid: &str, channel_name: &str, ts: u64) {
        let Some(channel) = self.find_channel(&self.fold(channel_name)) else {
            return;
        };
        let before = channel.data.lock().created_at;
        if ts < before {
            self.settle_older_channel(sid, channel_name, before, ts);
        }
    }

    /// Nobody has set the `+nt` a channel has.
    fn leave_defaults_untouched(&self, channel_name: &str) {
        if let Some(channel) = self.find_channel(&self.fold(channel_name)) {
            channel.data.lock().untouched_defaults = true;
        }
    }

    // ------------------------------------------------------- channel rename ---

    /// Rename a channel in place (draft/channel-rename): the entry keeps its
    /// members, modes, topic and metadata; the map key, every member's
    /// membership set, the history ring, read markers and the registration
    /// record move to the new name. A pure case change only updates the
    /// display name.
    pub fn rename_channel(
        &self,
        old_folded: &str,
        new_name: &str,
    ) -> Result<Arc<ChannelEntry>, RenameError> {
        self.rename_channel_then(old_folded, new_name, |_| {})
    }

    /// [`Self::rename_channel`], then `announce` the rename (to members and
    /// links) before the history order of either name is released: a
    /// multiline message that closes under the new name meanwhile goes out
    /// only after the rename did, so no client or server gets it for a
    /// name it does not know yet.
    pub fn rename_channel_then(
        &self,
        old_folded: &str,
        new_name: &str,
        announce: impl FnOnce(&Arc<ChannelEntry>),
    ) -> Result<Arc<ChannelEntry>, RenameError> {
        let new_folded = self.fold(new_name);
        let Some(channel) = self.find_channel(old_folded) else {
            return Err(RenameError::NoSuchChannel);
        };
        let mut moved_registration = false;
        // No multiline message is committed, nor a message redacted, under
        // either name meanwhile (see `Server::history_order`).
        let _order = self.history_order_of_both(old_folded, &new_folded);
        // Until the old name is gone (below), no message is recorded under
        // it: its history is on the way to the new name.
        let moving = self.history_move.write();
        // A concurrent rename may have moved this channel since the lookup.
        if !self
            .channels
            .get(old_folded)
            .is_some_and(|c| Arc::ptr_eq(c.value(), &channel))
        {
            return Err(RenameError::NoSuchChannel);
        }
        if new_folded != old_folded {
            // Claim the new key atomically; refuse if any channel holds it,
            // or if it is registered to another channel (live or not: the
            // registered name keeps its history), on every path including
            // a rename from a linked server.
            match self.channels.entry(new_folded.clone()) {
                Entry::Occupied(_) => return Err(RenameError::NameInUse),
                Entry::Vacant(_) if self.is_channel_registered(&new_folded) => {
                    return Err(RenameError::NameInUse);
                }
                Entry::Vacant(slot) => {
                    // History an earlier channel left under the new name is
                    // not this channel's; this channel's own history then
                    // moves over. Both are queued while the new name is
                    // still claimed but not yet reachable (so nothing said
                    // under it can be erased with the leftovers), and while
                    // the old name still points at this channel (so a JOIN
                    // that re-creates it cannot erase the history on its way
                    // to the new one).
                    self.history.erase_target(&new_folded);
                    self.history.rename_target(old_folded, &new_folded);
                    slot.insert(channel.clone());
                }
            }
            if let Some((_, id)) = self.registration_ids.remove(old_folded) {
                self.registration_ids.insert(new_folded.clone(), id);
            }
            if let Some((_, mut record)) = self.registered_channels.remove(old_folded) {
                record.folded = new_folded.clone();
                record.name = new_name.to_owned();
                self.registered_channels.insert(new_folded.clone(), record);
                if let Some(store) = self.chanreg.get() {
                    store.delete(old_folded);
                }
                moved_registration = true;
            }
            self.channels.remove(old_folded);
            self.bot_lists.renamed(self, old_folded, &new_folded);
            self.retarget_remote_batches(old_folded, new_name);
            self.renamed_channels
                .lock()
                .note(old_folded, &new_folded, &channel);
        }
        drop(moving);
        let (local_ids, remote_uids) = {
            let mut d = channel.data.lock();
            d.name = new_name.to_owned();
            (
                d.members.keys().copied().collect::<Vec<_>>(),
                d.remote_members.keys().cloned().collect::<Vec<_>>(),
            )
        };
        // Saved from the live channel, so only once it carries its new name.
        if moved_registration {
            self.persist_registered(&new_folded);
        }
        if new_folded == old_folded {
            self.calls.rename_channel(old_folded, &new_folded, new_name);
        }
        if new_folded != old_folded {
            for id in local_ids {
                if let Some(entry) = self.by_id.get(&id).map(|e| e.clone()) {
                    let mut d = entry.data.lock();
                    d.channels.remove(old_folded);
                    d.channels.insert(new_folded.clone());
                }
            }
            for uid in remote_uids {
                if let Some(mut set) = self.remote_channels.get_mut(&uid) {
                    set.remove(old_folded);
                    set.insert(new_folded.clone());
                }
            }
            // A running channel call moves with its channel, and so do read
            // markers (history and registration moved above).
            self.calls.rename_channel(old_folded, &new_folded, new_name);
            for mut markers in self.read_markers.iter_mut() {
                if let Some(time) = markers.remove(old_folded) {
                    markers.insert(new_folded.clone(), time);
                }
            }
        }
        announce(&channel);
        Ok(channel)
    }

    /// Announce a channel rename to local members: `RENAME` for clients with
    /// the cap, and a PART/JOIN + topic + NAMES resync for everyone else (the
    /// draft/channel-rename fallback).
    pub fn broadcast_rename(
        &self,
        channel: &Arc<ChannelEntry>,
        old_display: &str,
        source_mask: &str,
        reason: &str,
    ) {
        let (new_display, topic, names, quiet, anonymous, symbol) = {
            let d = channel.data.lock();
            let mut names: Vec<(String, MemberPrefix)> = d
                .members
                .values()
                .map(|m| (m.entry.nick(), m.prefix))
                .collect();
            names.extend(
                d.remote_members
                    .values()
                    .map(|m| (m.nick.clone(), m.prefix)),
            );
            (
                d.name.clone(),
                d.topic.clone(),
                names,
                d.modes.quiet,
                d.modes.anonymous,
                if d.modes.secret {
                    "@"
                } else if d.modes.private {
                    "*"
                } else {
                    "="
                },
            )
        };
        // RFC 2811: an anonymous (`+a`) channel must not learn who renamed
        // it, a quiet (`+q`) one nothing about its members.
        let anonymous_mask;
        let source_mask = if anonymous {
            let (n, u, h) = ANONYMOUS;
            anonymous_mask = format!("{n}!{u}@{h}");
            anonymous_mask.as_str()
        } else if quiet {
            self.info.name.as_str()
        } else {
            source_mask
        };
        let mut line = Line::server(source_mask)
            .command("RENAME")
            .param(old_display)
            .param(&new_display);
        if !reason.is_empty() {
            line = line.trailing(reason);
        }
        let event =
            crate::deliver::Event::new(line.body()).with_time(format_server_time(now_millis()));
        for (entry, _) in channel.member_snapshot() {
            let caps = entry.caps();
            if caps.has(crate::cap::Cap::ChannelRename) {
                crate::deliver::to_client(&entry, &event);
                continue;
            }
            // Fallback resync: the member sees itself leave the old name and
            // join the new one, then topic and NAMES restore its view.
            let mask = entry.hostmask();
            let nick = entry.nick();
            entry.send_line(
                Line::server(&mask)
                    .command("PART")
                    .param(old_display)
                    .trailing(&format!("Channel renamed to {new_display}")),
            );
            let join = Line::server(&mask).command("JOIN").param(&new_display);
            entry.send_line(if caps.has(crate::cap::Cap::ExtendedJoin) {
                let d = entry.data.lock();
                join.param(d.account.as_deref().unwrap_or("*"))
                    .trailing(&d.realname)
            } else {
                join
            });
            if let Some(t) = &topic {
                entry.send_line(
                    Line::server(&self.info.name)
                        .code(crate::numeric::RPL_TOPIC)
                        .param(&nick)
                        .param(&new_display)
                        .trailing(&t.text),
                );
            }
            let multi = caps.has(crate::cap::Cap::MultiPrefix);
            // Quiet and anonymous channels list only the member itself, as
            // their NAMES does.
            let rendered: Vec<String> = names
                .iter()
                .filter(|(n, _)| !(quiet || anonymous) || self.fold(n) == self.fold(&nick))
                .map(|(n, p)| format!("{}{n}", p.render(multi)))
                .collect();
            for chunk in rendered.chunks(12) {
                entry.send_line(
                    Line::server(&self.info.name)
                        .code(crate::numeric::RPL_NAMREPLY)
                        .param(&nick)
                        .param(symbol)
                        .param(&new_display)
                        .trailing(&chunk.join(" ")),
                );
            }
            entry.send_line(
                Line::server(&self.info.name)
                    .code(crate::numeric::RPL_ENDOFNAMES)
                    .param(&nick)
                    .param(&new_display)
                    .trailing("End of /NAMES list"),
            );
        }
    }

    /// Propagate a local channel rename to all peers (S2S).
    pub fn propagate_rename(&self, client_id: u64, old: &str, new: &str, reason: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Srename {
            source: self.local_uid(client_id),
            old: old.to_owned(),
            new: new.to_owned(),
            reason: reason.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Apply a channel rename arriving over a link: move the local state and
    /// resync local members.
    ///
    /// The frame goes on to the other links through `forward`. A rename
    /// this server must refuse (the new name is registered or taken here)
    /// is not passed on: the network is told to undo it instead (an `SRENAME` back
    /// from this server), so every server keeps the same name. An undo that
    /// is itself refused is not answered again.
    ///
    /// `forward` passes the frame on, in the history order of both names
    /// like the local announcement (see [`Self::rename_channel_then`]).
    pub fn remote_rename(
        &self,
        source: &str,
        old: &str,
        new: &str,
        reason: &str,
        forward: impl FnOnce(),
    ) {
        let old_folded = self.fold(old);
        let mut forward = Some(forward);
        let mut announce = |channel: &Arc<ChannelEntry>| {
            self.broadcast_rename(channel, old, &self.remote_source_mask(source), reason);
            if let Some(forward) = forward.take() {
                forward();
            }
        };
        match self.rename_channel_then(&old_folded, new, &mut announce) {
            Ok(_) => {}
            Err(RenameError::NameInUse) => {
                // A server as the source is an undo (only servers send
                // those; a user's rename names the user's uid).
                let undo = source == "*" || self.server_source_sid(source).is_some();
                if !undo {
                    let msg = crate::s2s::LinkMessage::Srename {
                        source: self.info.name.clone(),
                        old: new.to_owned(),
                        new: old.to_owned(),
                        reason: format!("{new} is already in use on {}", self.info.name),
                    };
                    self.propagate_to_links(&msg.to_line());
                } else {
                    tracing::warn!(%old, %new, %source, "channel rename undo refused");
                }
            }
            Err(RenameError::NoSuchChannel) => {
                if let Some(forward) = forward.take() {
                    forward();
                }
            }
        }
    }

    // ------------------------------------------------------ channel registration ---

    /// Attach the persistence store and load existing registrations.
    ///
    /// # Errors
    /// The stored Web Push subscriptions could not be read: starting
    /// without them would silently stop their notifications.
    pub fn attach_chanreg(
        &self,
        store: ChanRegStore,
        records: Vec<RegisteredChannel>,
    ) -> anyhow::Result<()> {
        // Fake SCRAM salts of unknown accounts stay the same across
        // restarts, as the stored real ones do. This seed comes before the
        // cloak key's (startup offers that later) and the first seed wins:
        // with persistence, rotating the cloak key leaves the salts as
        // they are.
        match store.server_secret("scram-fake-salt") {
            Ok(secret) => crate::scram::seed_fake_salts_from(&secret),
            Err(err) => tracing::warn!(%err, "scram: no stored secret for fake salts"),
        }
        let pushes = store
            .load_pushes()
            .map_err(|err| anyhow::anyhow!("loading Web Push subscriptions: {err}"))?;
        for (account, channels) in store.load_account_channels() {
            self.account_channels.insert(account, channels);
        }
        let now = now_millis();
        let expired_before = now.saturating_sub(crate::webpush::SUBSCRIPTION_TTL_MS);
        if let Err(err) = store.delete_expired_pushes(expired_before) {
            tracing::warn!(%err, "webpush: deleting expired push subscriptions failed");
        }
        for (account, sub) in pushes {
            if now.saturating_sub(sub.updated_ms) < crate::webpush::SUBSCRIPTION_TTL_MS {
                self.webpush.restore(&account, sub);
            }
        }
        for (account, device, json, updated_ms) in store.load_devices() {
            if json == "*" {
                self.keys.apply(&account, &device, None, updated_ms);
            } else if let Ok(record) = serde_json::from_str(&json) {
                self.keys.apply(&account, &device, Some(record), updated_ms);
            }
        }
        let _ = self.keys.take_changed();
        for (mail, waiting) in store.load_key_mail() {
            self.mailbox.store(mail, waiting);
        }
        for record in records {
            self.note_registration(&record.folded);
            self.registered_channels
                .insert(record.folded.clone(), record);
        }
        let bans = store.load_bans();
        let bots = store.load_channel_bots();
        let _ = self.chanreg.set(store);
        self.restore_bans(bans);
        self.bot_lists.load(self, bots);
        self.ensure_vapid();
        Ok(())
    }

    /// Every registered channel's (display name, founder).
    #[must_use]
    pub fn registered_channels_snapshot(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .registered_channels
            .iter()
            .map(|r| (r.name.clone(), r.founder.clone()))
            .collect();
        out.sort();
        out
    }

    /// How many lines [`Self::created_channel_lines`] may take when a peer
    /// brings the channel `folded`: none if it is here and not registered.
    pub(crate) fn saved_lines(&self, folded: &str) -> usize {
        let lines = |list: &[Ban]| list.len().div_ceil(LIST_LINE_ENTRIES);
        match self.registered_channels.get(folded) {
            Some(record) => {
                let lists = &record.lists;
                2 + lines(&lists.bans) + lines(&lists.exceptions) + lines(&lists.invex)
            }
            None if self.find_channel(folded).is_none() => 2,
            None => 0,
        }
    }

    /// Whether a channel is hidden from outsiders (`+s` or `+p`), also while
    /// nobody is in a registered one.
    #[must_use]
    pub fn is_channel_hidden(&self, folded: &str) -> bool {
        if let Some(channel) = self.find_channel(folded) {
            let d = channel.data.lock();
            return d.modes.secret || d.modes.private;
        }
        self.registered_channels
            .get(folded)
            .is_some_and(|r| r.mode_flags & (chanreg::MODE_SECRET | chanreg::MODE_PRIVATE) != 0)
    }

    /// Whether a channel is registered.
    #[must_use]
    pub fn is_channel_registered(&self, folded: &str) -> bool {
        self.registered_channels.contains_key(folded)
    }

    /// The founder account of a registered channel, if any.
    #[must_use]
    pub fn channel_founder(&self, folded: &str) -> Option<String> {
        self.registered_channels
            .get(folded)
            .map(|r| r.founder.clone())
    }

    /// Register a channel to `founder`, capturing its current topic and modes.
    /// Returns `false` if it is already registered.
    pub fn register_channel(&self, folded: &str, founder: &str) -> bool {
        if self.registered_channels.contains_key(folded) {
            return false;
        }
        let record = self
            .find_channel(folded)
            .map(|ch| build_registration(folded, founder, &ch))
            .unwrap_or_else(|| RegisteredChannel {
                folded: folded.to_owned(),
                name: folded.to_owned(),
                founder: founder.to_owned(),
                topic_text: None,
                topic_setby: String::new(),
                topic_setat: 0,
                mode_flags: chanreg::MODE_NO_EXTERNAL | chanreg::MODE_TOPIC_LOCK,
                key: None,
                limit: None,
                created_at: now_unix(),
                lists: chanreg::ChannelLists::default(),
                access: Vec::new(),
            });
        if let Some(store) = self.chanreg.get() {
            store.upsert(&record);
        }
        self.note_registration(folded);
        self.registered_channels.insert(folded.to_owned(), record);
        true
    }

    /// A channel is registered under `folded`: a new registration.
    fn note_registration(&self, folded: &str) {
        let id = self.last_registration.fetch_add(1, Ordering::SeqCst) + 1;
        self.registration_ids.insert(folded.to_owned(), id);
    }

    /// The identity of the registration under `folded`, if it is registered.
    fn registration_id(&self, folded: &str) -> Option<u64> {
        self.registration_ids.get(folded).map(|id| *id)
    }

    /// [`Server::register_channel`] for the account `founder` (its name and
    /// key), only while that registration still exists: checked
    /// under the lock `drop_account` removes accounts with, so a channel is
    /// never registered to an account that a drop already swept. `None`
    /// when the account is gone, else whether the channel was registered.
    pub fn register_channel_for(
        &self,
        folded: &str,
        founder: (&str, crate::account::AccountKey),
    ) -> Option<bool> {
        let _io = self.account_io.lock();
        let (name, key) = founder;
        if !self.accounts.info(name).is_some_and(|i| i.key == key) {
            return None;
        }
        Some(self.register_channel(folded, name))
    }

    /// Drop a channel registration entirely.
    pub fn drop_channel_registration(&self, folded: &str) {
        self.registration_ids.remove(folded);
        if self.registered_channels.remove(folded).is_some()
            && let Some(store) = self.chanreg.get()
        {
            store.delete(folded);
        }
        if self.find_channel(folded).is_none() {
            self.bot_lists.forget(self, folded);
        }
    }

    /// Refresh a registered channel's stored topic/modes from its live state
    /// (a no-op for unregistered channels). Call after a topic or mode change.
    pub fn persist_registered(&self, folded: &str) {
        if !self.registered_channels.contains_key(folded) {
            return;
        }
        let Some(channel) = self.find_channel(folded) else {
            return;
        };
        let mut live = build_registration(folded, "", &channel);
        self.update_registration(folded, |record| {
            live.founder = std::mem::take(&mut record.founder);
            live.access = std::mem::take(&mut record.access);
            *record = live;
        });
    }

    /// Change the registration of `folded` and store it. The entry stays
    /// locked meanwhile, so two changes cannot undo each other. Returns
    /// `None` if the channel is not registered.
    pub fn update_registration<R>(
        &self,
        folded: &str,
        change: impl FnOnce(&mut RegisteredChannel) -> R,
    ) -> Option<R> {
        let mut record = self.registered_channels.get_mut(folded)?;
        let result = change(&mut record);
        if let Some(store) = self.chanreg.get() {
            store.upsert(&record);
        }
        Some(result)
    }

    /// The registration of a channel, if it has one.
    #[must_use]
    pub fn channel_registration(&self, folded: &str) -> Option<RegisteredChannel> {
        self.registered_channels.get(folded).map(|r| r.clone())
    }

    /// What `account` gets when it joins a registered channel: operator as
    /// the founder, or what the access list says.
    #[must_use]
    pub fn channel_access(&self, folded: &str, account: &str) -> MemberPrefix {
        let Some(record) = self.registered_channels.get(folded) else {
            return MemberPrefix::default();
        };
        let account = self.fold(account);
        if self.fold(&record.founder) == account {
            return MemberPrefix {
                op: true,
                voice: false,
            };
        }
        let level = record
            .access
            .iter()
            .find(|a| self.fold(&a.account) == account)
            .map(|a| a.level);
        MemberPrefix {
            op: level == Some(chanreg::AccessLevel::Op),
            voice: level == Some(chanreg::AccessLevel::Voice),
        }
    }

    /// Propagate a local user's channel join to all peers (S2S).
    pub fn propagate_sjoin(&self, client_id: u64, channel_display: &str, prefix: MemberPrefix) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Sjoin {
            channel: channel_display.to_owned(),
            uid: self.local_uid(client_id),
            op: prefix.op,
            voice: prefix.voice,
            ts: self.channel_ts(channel_display),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Tell the peers what a channel that was just created here starts with,
    /// where they do not know it: every peer when its topic, modes and lists
    /// were restored from a registration (each server keeps its own), and TS6
    /// peers always (their new channels have no modes, ours have `+nt`).
    /// `origin` is the peer that brought the channel, if one did. Call after
    /// the first member's `SJOIN` went out, or they do not know the channel.
    pub fn propagate_created_channel(&self, channel: &ChannelEntry, origin: Option<&str>) {
        if self.links.is_empty() {
            return;
        }
        let d = channel.data.lock();
        if d.name.starts_with('&') {
            return;
        }
        let restored = self.registered_channels.contains_key(&self.fold(&d.name));
        drop(d);
        let lines = self.created_channel_lines(channel);
        for link in self.links.iter() {
            if restored || (link.ts6 && origin != Some(link.sid.as_str())) {
                for line in &lines {
                    link.send(line.clone());
                }
            }
        }
    }

    /// A user of another server was the first to join a channel that is
    /// registered here. Their server may not know the registration and made
    /// them its operator, which only the founder and the access list may be:
    /// take that back, network-wide. Not for a burst, whose channels lived on
    /// while this server was away and have the operators they were given.
    /// Call after [`Self::propagate_created_channel`].
    pub fn hold_to_access_list(&self, channel: &ChannelEntry, uid: &str) {
        let (display, op) = {
            let d = channel.data.lock();
            let op = d.remote_members.get(uid).is_some_and(|m| m.prefix.op);
            (d.name.clone(), op)
        };
        let folded = self.fold(&display);
        if !op || !self.is_channel_registered(&folded) {
            return;
        }
        let Some(user) = self.remote_user_by_uid(uid) else {
            return;
        };
        let allowed = user
            .account
            .as_deref()
            .is_some_and(|account| self.channel_access(&folded, account).op);
        if !allowed && self.netjoin_for(&user.server_sid).is_none() {
            self.server_mode_on_wire(&display, "-o", &[uid.to_owned()]);
        }
    }

    /// The modes of a channel that was just created here, for the peers, and
    /// its topic and lists, if they were restored from a registration.
    pub(crate) fn created_channel_lines(&self, channel: &ChannelEntry) -> Vec<Bytes> {
        use crate::s2s::LinkMessage;
        let d = channel.data.lock();
        let restored = self.registered_channels.contains_key(&self.fold(&d.name));
        let mut lines = Vec::new();
        if let Some(topic) = d.topic.as_ref().filter(|_| restored) {
            let msg = LinkMessage::Stopic {
                ts: d.created_at,
                channel: d.name.clone(),
                source: "*".to_owned(),
                set_by: topic.set_by.clone(),
                set_at: topic.set_at,
                text: topic.text.clone(),
            };
            lines.push(msg.to_line());
        }
        let (mut flags, args) = d.modes.render(true);
        flags.push_str(&cleared_default_modes(&d.name, &d.modes));
        let msg = LinkMessage::Smode {
            channel: d.name.clone(),
            source: "*".to_owned(),
            ts: d.created_at,
            flags,
            args,
        };
        lines.push(msg.to_line());
        if restored {
            lines.extend(list_lines(&d, d.created_at));
        }
        lines
    }

    /// Propagate a local topic change to all peers (S2S).
    pub fn propagate_topic(
        &self,
        client_id: u64,
        channel_display: &str,
        set_by: &str,
        set_at: u64,
        text: &str,
    ) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Stopic {
            ts: self.channel_ts(channel_display),
            channel: channel_display.to_owned(),
            source: self.local_uid(client_id),
            set_by: set_by.to_owned(),
            set_at,
            text: text.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Propagate a local channel mode change to all peers (S2S). `args` must
    /// already be in wire form (UIDs for `o`/`v` targets).
    pub fn propagate_mode(
        &self,
        client_id: u64,
        channel_display: &str,
        flags: &str,
        args: Vec<String>,
    ) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Smode {
            channel: channel_display.to_owned(),
            source: self.local_uid(client_id),
            ts: self.channel_ts(channel_display),
            flags: flags.to_owned(),
            args,
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// A channel's creation timestamp (0 if we do not have the channel).
    #[must_use]
    pub fn channel_ts(&self, channel_display: &str) -> u64 {
        self.find_channel(&self.fold(channel_display))
            .map_or(0, |c| c.data.lock().created_at)
    }

    /// Propagate a local kick to all peers (S2S). `target_uid` is the kicked
    /// user's network UID (local or remote).
    pub fn propagate_kick(
        &self,
        kicker_id: u64,
        channel_display: &str,
        target_uid: &str,
        reason: &str,
    ) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Skick {
            channel: channel_display.to_owned(),
            source: self.local_uid(kicker_id),
            target: target_uid.to_owned(),
            reason: reason.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Propagate a local user's away-state change to all peers (S2S).
    pub fn propagate_away(&self, client_id: u64, reason: Option<&str>) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Saway {
            uid: self.local_uid(client_id),
            reason: reason.map(str::to_owned),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Propagate a local user's login-state change to all peers (S2S).
    pub fn propagate_account(&self, client_id: u64, account: Option<&str>) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Saccount {
            uid: self.local_uid(client_id),
            account: account.unwrap_or("*").to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Propagate a local user's realname change to all peers (S2S).
    pub fn propagate_setname(&self, client_id: u64, realname: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Ssetname {
            uid: self.local_uid(client_id),
            realname: realname.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Propagate a local user's umode change to all peers (S2S), so oper status
    /// and invisibility are visible network-wide.
    pub fn propagate_umodes(&self, client_id: u64, flags: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Sumode {
            uid: self.local_uid(client_id),
            flags: flags.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// A server has appeared behind `peer_sid`: tell it which of our users are
    /// bots of plugins. One in between from before 1.17 has passed that on, but
    /// does not know it any more when it introduces our users to a new server.
    pub fn tell_of_plugin_bots(&self, peer_sid: &str) {
        let is_bot = |entry: &Arc<ClientEntry>| {
            let d = entry.data.lock();
            d.registered && d.of_server
        };
        let bots = self.clients.iter().filter(|entry| is_bot(entry));
        let ids: Vec<u64> = bots.map(|entry| entry.id).collect();
        for id in ids {
            let msg = crate::s2s::LinkMessage::Sumode {
                uid: self.local_uid(id),
                flags: format!("+{OF_SERVER_UMODE}"),
            };
            self.send_to_link(peer_sid, msg.to_line());
        }
    }

    /// `peer_sid` told us the modes of a user we do not know. While it bursts
    /// it may still introduce them: up to 1.4 a line from a server behind it,
    /// such as that of [`Self::tell_of_plugin_bots`], can overtake its burst.
    /// So the modes are kept until then. Returns whether they are.
    pub fn keep_early_umodes(&self, peer_sid: &str, uid: &str, flags: &str) -> bool {
        let known = self.client_by_uid(uid).is_some() || self.remote_user_by_uid(uid).is_some();
        let Some(link) = self
            .links
            .get(peer_sid)
            .filter(|link| !known && !link.ts6 && !link.burst_done.load(Ordering::SeqCst))
        else {
            return false;
        };
        let mut early = link.early_umodes.lock();
        let room = early.len() < MAX_EARLY_UMODES || early.contains_key(uid);
        let kept = early.get(uid).map_or(0, String::len);
        if !room || kept + flags.len() > MAX_EARLY_UMODE_BYTES {
            return false;
        }
        early.entry(uid.to_owned()).or_default().push_str(flags);
        true
    }

    /// The modes [`Self::keep_early_umodes`] has for a user whom `peer_sid`
    /// introduces now.
    #[must_use]
    pub fn take_early_umodes(&self, peer_sid: &str, uid: &str) -> Option<String> {
        self.links.get(peer_sid)?.early_umodes.lock().remove(uid)
    }

    /// Apply a remote user's umode change (`+o`, `-i`, …).
    pub fn remote_umode(&self, uid: &str, flags: &str) {
        let Some(folded) = self.remote_by_uid.get(uid).map(|f| f.clone()) else {
            return;
        };
        let Some(mut user) = self.remote_users.get_mut(&folded) else {
            return;
        };
        let mut adding = true;
        for c in flags.chars() {
            match c {
                '+' => adding = true,
                '-' => adding = false,
                'o' => user.oper = adding,
                'i' => user.invisible = adding,
                c if c == crate::command::BOT_UMODE => {
                    user.bot = adding;
                    self.bot_lists.touch();
                }
                crate::command::ONLY_ACCOUNTS_UMODE => user.only_accounts = adding,
                OF_SERVER_UMODE => user.of_server = adding,
                _ => {} // `+w` and friends are a local delivery choice
            }
        }
    }

    /// Deliver a `KNOCK` from another server to this server's channel operators
    /// (numeric 710), so knocking works when the ops live elsewhere.
    pub fn remote_knock(&self, channel_name: &str, mask: &str) {
        let Some(channel) = self.find_channel(&self.fold(channel_name)) else {
            return;
        };
        // Only a channel with an operator here can be told: without one the
        // knock does not hold the cooldown.
        let ops: Vec<_> = channel
            .member_snapshot()
            .into_iter()
            .filter(|(_, prefix)| prefix.op)
            .collect();
        if ops.is_empty() {
            return;
        }
        // This server's operators get one knock per channel per window,
        // wherever it comes from: two servers admitting one each must not
        // double what reaches them.
        let now = now_millis();
        let (display, previous) = {
            let mut d = channel.data.lock();
            if now.saturating_sub(d.last_knock_ms) < crate::command::KNOCK_DELAY_MS {
                return;
            }
            let previous = std::mem::replace(&mut d.last_knock_ms, now);
            (d.name.clone(), previous)
        };
        let mut told = false;
        for (member, _) in ops {
            let nick = member.nick();
            told |= member.try_send(
                Line::server(&self.info.name)
                    .code(crate::numeric::RPL_KNOCK)
                    .param(&nick)
                    .param(&display)
                    .param(mask)
                    .trailing("has asked for an invite")
                    .build(),
            );
        }
        // Nobody took it: the reservation goes back, unless a newer knock
        // has taken the cooldown since.
        if !told {
            let mut d = channel.data.lock();
            if d.last_knock_ms == now {
                d.last_knock_ms = previous;
            }
        }
    }

    /// Propagate a local `KNOCK` to every peer that has a member of the channel
    /// (its operators may live on another server).
    /// Returns whether it went to any linked server.
    pub fn propagate_knock(&self, source_uid: &str, channel_display: &str, mask: &str) -> bool {
        if self.links.is_empty() {
            return false;
        }
        let Some(channel) = self.find_channel(&self.fold(channel_display)) else {
            return false;
        };
        let sids: HashSet<String> = channel
            .data
            .lock()
            .remote_members
            .values()
            .map(|m| m.server_sid.clone())
            .collect();
        let peers: HashSet<String> = sids.iter().filter_map(|sid| self.route_for(sid)).collect();
        let bytes = crate::s2s::LinkMessage::Sknock {
            source: source_uid.to_owned(),
            channel: channel_display.to_owned(),
            mask: mask.to_owned(),
        }
        .to_line();
        // Delivered somewhere only if a link actually queued the frame.
        let mut sent = false;
        for peer in peers {
            if let Some(link) = self.links.get(&peer) {
                sent |= link.queue(bytes.clone());
            }
        }
        sent
    }

    /// Propagate a local user's displayed-host change to all peers (S2S).
    pub fn propagate_chghost(&self, client_id: u64, user: Option<&str>, host: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Schghost {
            user: user.map(str::to_owned),
            uid: self.local_uid(client_id),
            host: host.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Propagate an operator broadcast (WALLOPS) to all peers (S2S).
    pub fn propagate_wallops(&self, source: &str, text: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Swallops {
            source: source.to_owned(),
            text: text.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Hold this while committing a multiline message to the history `key`
    /// (a channel's folded name, a conversation's pair key) — storing,
    /// delivering and relaying it — or while redacting a message there,
    /// from the lookup to the relay. A redaction then either finds the
    /// message and goes out after its lines, on every link, or finds
    /// nothing (an open batch it marks instead). Never held across plugin
    /// calls or an `.await`, and never two at once.
    pub fn history_order(&self, key: &str) -> parking_lot::MutexGuard<'_, ()> {
        self.history_order[history_order_stripe(key)].lock()
    }

    /// Which of the [`Self::history_order`] locks `key` shares: a rename
    /// takes the lower of its two names' first (for tests that order a
    /// commit against a rename).
    #[doc(hidden)]
    #[must_use]
    pub fn history_order_stripe_of(key: &str) -> usize {
        history_order_stripe(key)
    }

    /// How many multiline messages have delivered their lines and wait for
    /// their history order to commit (for tests that order a commit
    /// against a rename).
    #[doc(hidden)]
    #[must_use]
    pub fn multiline_commits_waiting(&self) -> usize {
        self.commits_waiting.load(Ordering::SeqCst)
    }

    /// Note that a multiline message waits for its commit (`true`) or got
    /// its order (`false`).
    pub(crate) fn note_commit_waiting(&self, waiting: bool) {
        if waiting {
            self.commits_waiting.fetch_add(1, Ordering::SeqCst);
        } else {
            self.commits_waiting.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Whether the [`Self::history_order`] of `key` is held now (for
    /// tests that order a commit against a rename).
    #[doc(hidden)]
    #[must_use]
    pub fn history_order_is_held(&self, key: &str) -> bool {
        self.history_order[history_order_stripe(key)].is_locked()
    }

    /// [`Self::history_order`] of two keys at once, for a channel rename:
    /// taken in stripe order, so two renames can't deadlock. While it is
    /// held, nothing is committed or redacted under either name, so a
    /// commit that holds the order of the name it found keeps it until it
    /// is done.
    fn history_order_of_both(
        &self,
        a: &str,
        b: &str,
    ) -> (
        parking_lot::MutexGuard<'_, ()>,
        Option<parking_lot::MutexGuard<'_, ()>>,
    ) {
        let (first, second) = {
            let (x, y) = (history_order_stripe(a), history_order_stripe(b));
            (x.min(y), (x != y).then_some(x.max(y)))
        };
        let first = self.history_order[first].lock();
        (
            first,
            second.map(|stripe| self.history_order[stripe].lock()),
        )
    }

    /// The [`Self::history_order`] locks of all of `keys`, taken in stripe
    /// order (as [`Self::history_order_of_both`] takes two).
    fn history_order_of_all(&self, keys: &[&str]) -> Vec<parking_lot::MutexGuard<'_, ()>> {
        let mut stripes: Vec<usize> = keys.iter().map(|k| history_order_stripe(k)).collect();
        stripes.sort_unstable();
        stripes.dedup();
        stripes
            .into_iter()
            .map(|stripe| self.history_order[stripe].lock())
            .collect()
    }

    /// Propagate a local message redaction to all peers (S2S). Flooded like
    /// WALLOPS: every server holding replayable history for the target must
    /// delete the message. `sealed_for`: the account an encrypted direct
    /// message was for.
    pub fn propagate_redact(
        &self,
        client_id: u64,
        target: &str,
        msgid: &str,
        reason: &str,
        removed: &[Arc<crate::history::StoredMessage>],
        sealed_for: Option<&str>,
    ) {
        let mut lines = self.relayed_lines.lock().take(msgid);
        if self.links.is_empty() {
            return;
        }
        let sealed = removed.iter().any(|m| crate::e2ee::is_sealed(m));
        // Not remembered (relayed before a restart, or long ago): a
        // multiline message was relayed in the pieces its stored text cuts
        // into, so the line msgids follow from it. The first line is the
        // batch msgid itself; a message of one piece has no others.
        // (An encrypted one is always relayed whole.)
        if lines.is_empty()
            && !sealed
            && let Some(message) = removed
                .iter()
                .find(|m| m.msgid == msgid && m.kind.is_message())
        {
            lines = crate::history::message_pieces(message)
                .into_iter()
                .enumerate()
                .skip(1)
                .map(|(index, (_, concat))| crate::s2s::batch_line_msgid(msgid, index, concat))
                .collect();
        }
        // Lines this server stored one by one (the batch came through a
        // server older than 1.9.1): every server on that path stored them
        // under the same msgids.
        for message in removed {
            if message.msgid != msgid && !lines.contains(&message.msgid) {
                lines.push(message.msgid.clone());
            }
        }
        let source = self.local_uid(client_id);
        // The batch msgid for 1.9.1 servers, then each line msgid for older
        // ones, which stored a relayed multiline message line by line (a
        // 1.9.1 server finds no such line and tells no client).
        for msgid in std::iter::once(msgid.to_owned()).chain(lines) {
            let msg = crate::s2s::LinkMessage::Sredact {
                source: source.clone(),
                target: target.to_owned(),
                msgid,
                reason: reason.to_owned(),
                sealed_for: sealed_for.map(str::to_owned),
            };
            self.propagate_to_links(&msg.to_line());
        }
    }

    /// A REDACT from elsewhere removed `msgid`, a multiline channel message
    /// this server sent out: name its lines over every link too (with the
    /// server as source, so each server takes them whichever side they come
    /// from). Servers older than 1.9.1 stored the lines one by one, under the
    /// line msgids given here: every server passes a batch's lines on under
    /// them, while the server that made the REDACT names those its own
    /// record gives, which a plugin there or on the way may have changed.
    /// This server's record is the text and target it relayed, so the names
    /// hold after a restart too.
    fn name_own_batch_lines(
        &self,
        target: &str,
        channels: &[Arc<ChannelEntry>],
        msgid: &str,
        reason: &str,
        removed: &[Arc<crate::history::StoredMessage>],
    ) {
        if self.links.is_empty() || !self.history.is_own_msgid(msgid) {
            return;
        }
        // Remembered while it went out (also when this server's record has
        // left its history), if it went to this channel; else from the
        // record removed here.
        // The channel it went to is one of `channels` (see `remote_redact`).
        let mut lines = Vec::new();
        for channel in channels {
            if lines.is_empty() {
                lines = self.relayed_lines.lock().take_in(msgid, channel);
            }
        }
        if lines.is_empty()
            && let Some(message) = removed
                .iter()
                .find(|m| m.msgid == msgid && m.kind.is_message())
        {
            lines = crate::history::message_pieces(message)
                .into_iter()
                .enumerate()
                .skip(1)
                .map(|(index, (_, concat))| crate::s2s::batch_line_msgid(msgid, index, concat))
                .collect();
        }
        for line in lines {
            let msg = crate::s2s::LinkMessage::Sredact {
                source: "*".to_owned(),
                target: target.to_owned(),
                msgid: line,
                reason: reason.to_owned(),
                sealed_for: None,
            };
            self.propagate_to_links(&msg.to_line());
        }
    }

    /// Remember that a line of the local multiline message `batch` was
    /// relayed under `line` (see [`Server::propagate_redact`]).
    pub fn note_relayed_line(&self, batch: &str, line: &str, target: &str) {
        // The first line is the batch msgid itself, named anyway.
        if !self.links.is_empty() && line != batch {
            let channel = self.find_channel(&self.fold(target.trim_start_matches(['@', '+'])));
            self.relayed_lines
                .lock()
                .note(batch, line, channel.as_ref());
        }
    }

    /// The users here to tell, besides the sender, that the direct messages
    /// to `target` were redacted: the one with that nick. Encrypted ones are
    /// for an account (`sealed_for`): all its users, who may have them under
    /// another nick (see [`Self::keep_sealed`]), or from the history. Whoever
    /// else has the nick by now is not told.
    pub(crate) fn redaction_recipients(
        &self,
        target: &str,
        sealed_for: Option<&str>,
    ) -> Vec<Arc<ClientEntry>> {
        let mut users = match sealed_for {
            Some(account) => self.local_users_of_account(&self.fold(account)),
            None => self.find_client(&self.fold(target)).into_iter().collect(),
        };
        users.retain(|user| user.caps().has(crate::cap::Cap::MessageRedaction));
        users
    }

    /// Apply a message redaction arriving over a link: delete the message from
    /// local history and tell capable local clients (draft/message-redaction).
    /// `sealed_for`: the peer says that it is an encrypted direct message for
    /// that account.
    pub fn remote_redact(
        &self,
        source: &str,
        target: &str,
        msgid: &str,
        reason: &str,
        sealed_for: Option<&str>,
    ) {
        let mask = self.remote_source_mask(source);
        // In the history order of the conversation (see
        // [`Self::history_order`]): a multiline message from a peer being
        // completed meanwhile is either still open here, or already stored.
        let (_, base) = match target.split_at_checked(1) {
            Some((s @ ("@" | "+"), rest)) if self.is_channel(rest) => (s, rest),
            _ => ("", target),
        };
        // A direct message was to that account, else to who has the nick
        // (also an account nobody is logged in to, see [`Self::keep_sealed`]).
        let party = match sealed_for {
            Some(account) => format!("a:{}", self.fold(account)),
            None => self.dm_identity_lookup(target),
        };
        let key = if self.is_channel(base) {
            self.fold(base)
        } else {
            let nick = mask.split('!').next().unwrap_or(&mask);
            crate::history::pair_key(&self.dm_identity(nick), &party)
        };
        // Channels renamed away from the name (the peer has not seen the
        // rename yet): the message may be stored under the name one has
        // now (or had last, if it is gone). Their orders are held too, so
        // nothing is committed there meanwhile.
        let moved_from = |key: &str| -> Vec<(Option<Arc<ChannelEntry>>, String)> {
            if !self.is_channel(target) {
                return Vec::new();
            }
            let routes = self.renamed_channels.lock().get(key);
            routes
                .into_iter()
                .map(|(live, last)| {
                    // Live only while listed under the name its route has:
                    // an entry reaped while something still holds it is
                    // gone, and its history is where its route says.
                    let live = live
                        .filter(|c| self.find_channel(&last).is_some_and(|f| Arc::ptr_eq(&f, c)));
                    let now = live
                        .as_ref()
                        .map_or(last, |channel| self.fold(&channel.data.lock().name));
                    (live, now)
                })
                .filter(|(_, now)| now != key)
                .collect()
        };
        let same_routes = |a: &[(Option<Arc<ChannelEntry>>, String)],
                           b: &[(Option<Arc<ChannelEntry>>, String)]| {
            a.len() == b.len()
                && a.iter().zip(b).all(|((x, m), (y, n))| {
                    m == n
                        && match (x, y) {
                            (Some(x), Some(y)) => Arc::ptr_eq(x, y),
                            (None, None) => true,
                            _ => false,
                        }
                })
        };
        // Checked again once the orders are held: a rename meanwhile (it
        // holds the orders of both its names) may have moved one on.
        let (moved, _order) = loop {
            let moved = moved_from(&key);
            let mut keys = vec![key.as_str()];
            keys.extend(moved.iter().map(|(_, now)| now.as_str()));
            let order = self.history_order_of_all(&keys);
            if same_routes(&moved, &moved_from(&key)) {
                break (moved, order);
            }
        };
        // A multiline message still being collected is redacted before it is
        // complete: its remaining lines are still taken in, and its end then
        // delivers and stores nothing.
        {
            let folded = self.fold(base);
            if let Some(batch) = self.remote_batches.lock().get_mut(msgid) {
                // Under its destination's name, or one it had before a
                // rename (a peer that has not seen the rename yet), as its
                // lines are matched.
                let base_of = |name: &str| name.trim_start_matches(['@', '+']).to_owned();
                if self.fold(&base_of(&batch.target)) == folded
                    || batch.earlier.iter().any(|name| base_of(name) == folded)
                {
                    batch.redacted = true;
                }
            }
        }
        let build = |display: &str, msgid: &str| {
            let mut line = Line::server(&mask)
                .command("REDACT")
                .param(display)
                .param(msgid);
            if !reason.is_empty() {
                line = line.trailing(reason);
            }
            crate::deliver::Event::new(line.body()).with_time(format_server_time(now_millis()))
        };
        // A multiline message that came through a server older than 1.9.1
        // is stored, and was shown, line by line: each line is redacted
        // under the msgid its clients saw.
        let shown = |removed: Vec<Arc<crate::history::StoredMessage>>| -> Vec<String> {
            if removed.is_empty() {
                // A line msgid that names nothing here was sent for servers
                // that stored the lines one by one: this one stored (and
                // showed) the whole batch, which its own REDACT covers.
                // Only when this server took the line into a batch it
                // collected: a line it showed on its own (from a server
                // older than 1.9.1) that left its history is still named.
                let collected = crate::s2s::parse_batch_line_msgid(msgid)
                    .is_some_and(|(batch, _)| self.relayed_lines.lock().knows(batch, msgid));
                if collected {
                    Vec::new()
                } else {
                    vec![msgid.to_owned()]
                }
            } else {
                removed.iter().map(|m| m.msgid.clone()).collect()
            }
        };
        if self.is_channel(target) {
            let folded = self.fold(target);
            let mut removed = self.history.redact_all(&folded, msgid);
            let here = self.find_channel(&folded);
            // The channels told: the one under this name, unless the
            // message turns out to be in the channel renamed away from it.
            let mut channels: Vec<Arc<ChannelEntry>> = here.iter().cloned().collect();
            // Not under this name: under the name a channel renamed away
            // from it has now, or had last (their orders are held), if it
            // is there. A msgid names one message, so a channel that took
            // the name since keeps its own, and only the channel it is
            // found in is told.
            if removed.is_empty() && !moved.is_empty() {
                let mut found = None;
                for (live, now) in &moved {
                    // Every one is asked: the message may still be on disk.
                    let gone = self.history.redact_all(now, msgid);
                    if found.is_none() && !gone.is_empty() {
                        removed = gone;
                        found = Some(live.clone().or_else(|| self.find_channel(now)));
                    }
                }
                match found {
                    Some(channel) => channels = channel.into_iter().collect(),
                    // In no history in memory, with one channel that may
                    // have held it, and no other under the name: that one.
                    None if channels.is_empty() && moved.len() == 1 && moved[0].0.is_some() => {
                        channels = moved[0].0.iter().cloned().collect();
                    }
                    None => {
                        // Several may have held it: none is told, as the
                        // REDACT carries its source and reason, not for
                        // another channel to see. Its remembered lines are
                        // looked for in each.
                        channels.extend(moved.iter().filter_map(|(live, _)| live.clone()));
                        self.name_own_batch_lines(target, &channels, msgid, reason, &removed);
                        return;
                    }
                }
            }
            self.name_own_batch_lines(target, &channels, msgid, reason, &removed);
            let ids = shown(removed);
            for channel in channels {
                let display = channel.data.lock().name.clone();
                for id in &ids {
                    crate::deliver::to_channel_capped(
                        &channel,
                        &build(&display, id),
                        crate::cap::Cap::MessageRedaction,
                        None,
                    );
                }
            }
        } else {
            // A DM redaction: the pair key is symmetric between the author and
            // the local target.
            let removed = self.history.redact_all(&key, msgid);
            let named = self.fold(target);
            let sealed = sealed_for.is_some() || removed.iter().any(|m| crate::e2ee::is_sealed(m));
            let account = party.strip_prefix("a:").filter(|_| sealed);
            let users = self.redaction_recipients(target, account);
            let ids = shown(removed);
            for user in users {
                let nick = user.nick();
                let to = if self.fold(&nick) == named {
                    target
                } else {
                    &nick
                };
                for id in &ids {
                    crate::deliver::to_client_capped(
                        &user,
                        &build(to, id),
                        crate::cap::Cap::MessageRedaction,
                    );
                }
            }
        }
    }

    /// Propagate a network-wide ban (G-Line) add/remove to all peers (S2S).
    /// Tell the network that the G-Line `set_by` set on `mask` ended, and
    /// only that one (peers before 1.8 drop every G-Line on the mask).
    pub fn propagate_gline_by(&self, mask: &str, set_by: &str) {
        self.propagate_gline(false, mask, set_by, GLINE_BY_SETTER);
    }

    pub fn propagate_gline(&self, add: bool, mask: &str, set_by: &str, reason: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Sban {
            add,
            mask: mask.to_owned(),
            set_by: set_by.to_owned(),
            reason: reason.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Apply a remote user's realname change and announce it to local
    /// co-members with `setname`.
    pub fn remote_setname(&self, uid: &str, realname: &str) {
        let Some(folded) = self.remote_by_uid.get(uid).map(|f| f.clone()) else {
            return;
        };
        let user = {
            let Some(mut user) = self.remote_users.get_mut(&folded) else {
                return;
            };
            user.realname = realname.to_owned();
            user.clone()
        };
        let line = self.remote_user_event(
            &user,
            Line::user(&user.nick, &user.user, &user.host)
                .command("SETNAME")
                .trailing(realname)
                .body(),
        );
        self.announce_to_remote_comembers(uid, &line, crate::cap::Cap::SetName);
    }

    /// Apply a remote user's displayed-host change, and a new user name if it has
    /// one, and announce it to local co-members with `chghost` (prefixed with
    /// the *old* mask, per the spec).
    pub fn remote_chghost(&self, uid: &str, host: &str, username: Option<&str>) {
        let Some(folded) = self.remote_by_uid.get(uid).map(|f| f.clone()) else {
            return;
        };
        let (user, old_user, old_host) = {
            let Some(mut user) = self.remote_users.get_mut(&folded) else {
                return;
            };
            let old_host = std::mem::replace(&mut user.host, host.to_owned());
            let old_user = user.user.clone();
            if let Some(username) = username {
                user.user = username.to_owned();
            }
            (user.clone(), old_user, old_host)
        };
        for channel in self.remote_membership_channels(uid) {
            if let Some(member) = channel.data.lock().remote_members.get_mut(uid) {
                member.user.clone_from(&user.user);
                member.host.clone_from(&user.host);
            }
        }
        let line = self.remote_user_event(
            &user,
            Line::user(&user.nick, &old_user, &old_host)
                .command("CHGHOST")
                .param(&user.user)
                .param(host)
                .body(),
        );
        self.announce_to_remote_comembers(uid, &line, crate::cap::Cap::ChgHost);
    }

    /// Apply an operator broadcast arriving over a link: fan it out to local
    /// umode `+w` users as `:<source> WALLOPS :<text>`.
    pub fn remote_wallops(&self, source: &str, text: &str) {
        let line = Line::server(source)
            .command("WALLOPS")
            .trailing(text)
            .build();
        self.wallops(&line);
    }

    /// Apply a cross-server invitation targeting one of our local users:
    /// record the pending invite on the channel, deliver the INVITE line to
    /// the target, and tell `invite-notify` members.
    pub fn remote_invite(&self, source_uid: &str, target_uid: &str, channel_name: &str) {
        let folded = self.fold(channel_name);
        let Some(channel) = self.find_channel(&folded) else {
            return;
        };
        let Some(target) = target_uid
            .strip_prefix(&self.info.sid)
            .and_then(|rest| rest.parse::<u64>().ok())
            .and_then(|id| self.by_id.get(&id).map(|c| c.clone()))
        else {
            return;
        };
        let Some(source) = self.remote_user_by_uid(source_uid) else {
            return;
        };
        let (target_nick, display) = {
            let name = channel.data.lock().name.clone();
            (target.nick(), name)
        };
        {
            let folded = self.fold(&target_nick);
            let mut data = channel.data.lock();
            let by_op = data
                .remote_members
                .get(source_uid)
                .is_some_and(|m| m.prefix.op);
            data.add_invite(folded, Invite::by(by_op));
        }
        let body = Line::user(&source.nick, &source.user, &source.host)
            .command("INVITE")
            .param(&target_nick)
            .param(&display)
            .body();
        let event = crate::deliver::Event::new(body)
            .with_time(format_server_time(now_millis()))
            .with_account(source.account.clone());
        if !target.silences(&source.hostmask(), self.info.casemapping) {
            crate::deliver::to_client(&target, &event);
        }
        crate::deliver::to_channel_capped(&channel, &event, crate::cap::Cap::InviteNotify, None);
    }

    /// Record a pending invitation learned from a peer's burst (`SINVITE` with
    /// a `*` source): no notification, just the `+i` bypass, so an invite issued
    /// before the link came up is not lost.
    pub fn remote_invite_pending(&self, folded_nick: &str, channel_name: &str) {
        let Some(channel) = self.find_channel(&self.fold(channel_name)) else {
            return;
        };
        let mut data = channel.data.lock();
        if data.invited.len() >= MAX_PENDING_INVITES {
            return;
        }
        // The burst does not say who invited them.
        data.add_invite(folded_nick.to_owned(), Invite::ByMember);
    }

    /// Propagate a local user's channel part to all peers (S2S).
    pub fn propagate_spart(&self, client_id: u64, channel_display: &str, reason: &str) {
        if self.links.is_empty() {
            return;
        }
        let msg = crate::s2s::LinkMessage::Spart {
            channel: channel_display.to_owned(),
            uid: self.local_uid(client_id),
            reason: reason.to_owned(),
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Find a remote user by UID (linear scan; the remote set is small).
    pub(crate) fn remote_user_by_uid(&self, uid: &str) -> Option<RemoteUser> {
        let folded = self.remote_by_uid.get(uid)?;
        self.remote_users.get(folded.value()).map(|r| r.clone())
    }

    /// A remote user joined `channel_name` (with the given channel prefix): add
    /// them and tell local members. Re-joins refresh the stored prefix (burst).
    ///
    /// `peer_ts` is the sender's channel-creation timestamp. When both sides
    /// independently created the channel (the classic netjoin conflict), the
    /// **older channel wins** (TS6 rules): the younger side wipes its modes and
    /// every member's status, because for the winner that channel never
    /// existed. A `0` timestamp means "unknown" and never resolves.
    ///
    /// Returns the channel if this join created it here: the caller then
    /// owes the other links [`Self::propagate_created_channel`].
    pub fn remote_join(
        self: &Arc<Self>,
        channel_name: &str,
        uid: &str,
        prefix: MemberPrefix,
        peer_ts: u64,
    ) -> Option<Arc<ChannelEntry>> {
        let user = self.remote_user_by_uid(uid)?;
        let folded = self.fold(channel_name);
        // The same guard local JOINs use: while it is alive the channel cannot
        // be reaped out from under this insertion.
        let (channel, created, _guard) = self.begin_join(&folded, channel_name);
        if !created {
            self.reconcile_channel_ts(&channel, peer_ts);
        } else if peer_ts > 0 {
            channel.data.lock().created_at = peer_ts;
        }
        // If our (older) channel won, the joining member arrives with no status.
        let prefix = if self.channel_ts_wins_over(&channel, peer_ts) {
            MemberPrefix::default()
        } else {
            prefix
        };
        let (display, already) = {
            let mut d = channel.data.lock();
            let already = d
                .remote_members
                .insert(
                    uid.to_owned(),
                    RemoteMember {
                        nick: user.nick.clone(),
                        user: user.user.clone(),
                        host: user.host.clone(),
                        server_sid: user.server_sid.clone(),
                        prefix,
                    },
                )
                .is_some();
            (d.name.clone(), already)
        };
        self.remote_channels
            .entry(uid.to_owned())
            .or_default()
            .insert(folded);
        self.touch_bots_if(user.bot);
        let new_channel = created.then(|| channel.clone());
        if already {
            return new_channel; // a burst re-join: membership refreshed, nothing to announce
        }
        // Rendered per recipient like a local JOIN, so `extended-join` clients
        // get the account/realname suffix and `server-time` clients a `@time`.
        let body = Line::user(&user.nick, &user.user, &user.host)
            .command("JOIN")
            .param(&display)
            .body();
        let account_token = user.account.clone().unwrap_or_else(|| "*".to_owned());
        let join = crate::deliver::Event::new(body)
            .with_time(format_server_time(now_millis()))
            .with_account(user.account.clone())
            .with_bot(user.bot)
            .with_oper(user.oper)
            .with_suffix(
                crate::cap::Cap::ExtendedJoin,
                format!(" {account_token} :{}", user.realname),
            );
        // During the peer's burst the JOINs travel in its `netjoin` batch:
        // opened and delivered in one pass over the members, so nobody gets
        // the tagged JOIN without the batch's start.
        let batch = self.netjoin_for(&user.server_sid);
        match &batch {
            Some(batch) => {
                for (entry, _) in channel.member_snapshot() {
                    batch.deliver(&entry, &join);
                }
            }
            None => crate::deliver::to_channel(&channel, &join, None), // local members only
        }
        if let Some(account) = &user.account {
            crate::metadata::announce_remote_join(
                self,
                &channel,
                &user.nick,
                account,
                batch.as_deref(),
            );
        }
        self.record_channel_event(
            &self.fold(&display),
            &display,
            &user.hostmask(),
            crate::history::MessageKind::Join,
            String::new(),
        );
        new_channel
    }

    /// Whether our view of the channel is the authoritative (older) one, so a
    /// peer's member status and modes must be discarded.
    fn channel_ts_wins_over(&self, channel: &Arc<ChannelEntry>, peer_ts: u64) -> bool {
        if peer_ts == 0 {
            return false; // unknown timestamp: no resolution
        }
        channel.data.lock().created_at < peer_ts
    }

    /// Resolve a channel-timestamp conflict with a peer. If the peer's channel
    /// is older, ours never legitimately existed: adopt their timestamp, wipe
    /// our modes and every member's status, and tell local members what changed.
    fn reconcile_channel_ts(&self, channel: &Arc<ChannelEntry>, peer_ts: u64) {
        if peer_ts == 0 {
            return;
        }
        let (display, changes) = {
            let mut d = channel.data.lock();
            if peer_ts >= d.created_at {
                return; // we are the older (or equal) side: nothing to give up
            }
            d.created_at = peer_ts;
            d.untouched_defaults = false;

            // Build the deltas that take our view down to a blank channel, so
            // local clients see exactly what they lost.
            let mut changes: Vec<(char, Option<String>)> = Vec::new();
            for bm in BOOL_MODES {
                if (bm.get)(&d.modes) {
                    (bm.set)(&mut d.modes, false);
                    changes.push((bm.letter, None));
                }
            }
            if d.modes.key.take().is_some() {
                changes.push(('k', Some("*".to_owned())));
            }
            if d.modes.limit.take().is_some() {
                changes.push(('l', None));
            }
            let mut lost_status = |prefix: MemberPrefix, nick: String| {
                if prefix.op {
                    changes.push(('o', Some(nick.clone())));
                }
                if prefix.voice {
                    changes.push(('v', Some(nick)));
                }
            };
            for member in d.members.values_mut() {
                let prefix = std::mem::take(&mut member.prefix);
                if prefix.op || prefix.voice {
                    lost_status(prefix, member.entry.nick());
                }
            }
            for member in d.remote_members.values_mut() {
                let prefix = std::mem::take(&mut member.prefix);
                lost_status(prefix, member.nick.clone());
            }
            // The winner ignores our lists, so keeping them would leave a
            // ban in force on this side of the network only. The same goes
            // for invitations.
            for (letter, list) in [
                ('b', std::mem::take(&mut d.bans)),
                ('e', std::mem::take(&mut d.exceptions)),
                ('I', std::mem::take(&mut d.invex)),
            ] {
                changes.extend(list.into_iter().map(|ban| (letter, Some(ban.mask))));
            }
            d.invited.clear();
            (d.name.clone(), changes)
        };
        if changes.is_empty() {
            return;
        }
        let flags: String = changes.iter().map(|(letter, _)| *letter).collect();
        self.bot_lists.modes_changed(&flags);
        let channel_name: &str = &display;
        tracing::info!(
            channel = channel_name,
            peer_ts,
            "channel timestamp conflict: older peer channel wins, dropping local modes, lists and status"
        );
        let flags: String = changes.iter().map(|(letter, _)| *letter).collect();
        let args: Vec<String> = changes.into_iter().filter_map(|(_, arg)| arg).collect();
        for (flags, args) in mode_lines(&display, &format!("-{flags}"), &args) {
            let mut line = Line::server(&self.info.name)
                .command("MODE")
                .param(&display)
                .param(&flags);
            for arg in args {
                line = line.param(arg);
            }
            let event = crate::deliver::Event::new(line.body());
            crate::deliver::to_channel(channel, &event, None);
        }
    }

    /// A remote user left `channel_name`.
    pub fn remote_part(&self, channel_name: &str, uid: &str, reason: &str) {
        let folded = self.fold(channel_name);
        let Some(channel) = self.find_channel(&folded) else {
            return;
        };
        let (removed, display) = {
            let mut d = channel.data.lock();
            (d.remote_members.remove(uid).is_some(), d.name.clone())
        };
        if removed {
            if let Some(mut set) = self.remote_channels.get_mut(uid) {
                set.remove(&folded);
            }
            if let Some(user) = self.remote_user_by_uid(uid) {
                let part = self.remote_user_event(
                    &user,
                    Line::user(&user.nick, &user.user, &user.host)
                        .command("PART")
                        .param(&display)
                        .trailing(reason)
                        .body(),
                );
                self.touch_bots_if(user.bot);
                crate::deliver::to_channel(&channel, &part, None);
                self.record_channel_event(
                    &folded,
                    &display,
                    &user.hostmask(),
                    crate::history::MessageKind::Part,
                    reason.to_owned(),
                );
            }
            self.reap_channel(&folded);
        }
    }

    /// The local client id embedded in `uid`, if it is in our UID namespace.
    pub(crate) fn local_id_of_uid(&self, uid: &str) -> Option<u64> {
        uid.strip_prefix(&self.info.sid)
            .and_then(|rest| rest.parse::<u64>().ok())
    }

    /// The current nickname behind a network UID — a local client's or a
    /// remote user's (used by the TS6 bridge to address message targets).
    #[must_use]
    pub fn nick_of_uid(&self, uid: &str) -> Option<String> {
        if let Some(id) = self.local_id_of_uid(uid) {
            return self.by_id.get(&id).map(|e| e.nick());
        }
        self.remote_user_by_uid(uid).map(|u| u.nick)
    }

    /// Whether the user `uid`, local or remote, is an operator, and invisible.
    pub(crate) fn oper_and_invisible(&self, uid: &str) -> (bool, bool) {
        if let Some(id) = self.local_id_of_uid(uid) {
            return self.by_id.get(&id).map_or((false, false), |entry| {
                let d = entry.data.lock();
                (d.oper, d.invisible)
            });
        }
        self.remote_user_by_uid(uid)
            .map_or((false, false), |u| (u.oper, u.invisible))
    }

    /// The channels the remote user `uid` is in (folded names).
    pub(crate) fn channels_of_remote(&self, uid: &str) -> Vec<String> {
        self.remote_channels
            .get(uid)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// The display source for an S2S event: the acting user's hostmask, our
    /// server name for `*` (server-originated, e.g. burst), or the raw uid as a
    /// last resort.
    pub(crate) fn remote_source_mask(&self, source: &str) -> String {
        if source == "*" {
            return self.info.name.clone();
        }
        if let Some(id) = self.local_id_of_uid(source)
            && let Some(entry) = self.by_id.get(&id)
        {
            return entry.hostmask();
        }
        match self.remote_user_by_uid(source) {
            Some(user) => user.hostmask(),
            None => source.to_owned(),
        }
    }

    /// The display nick for an S2S event source (see [`Self::remote_source_mask`]).
    fn remote_source_nick(&self, source: &str) -> String {
        let mask = self.remote_source_mask(source);
        mask.split('!').next().unwrap_or(&mask).to_owned()
    }

    /// Apply a topic change relayed over S2S and announce it to local members.
    pub fn remote_topic(
        &self,
        channel_name: &str,
        source: &str,
        set_by: &str,
        set_at: u64,
        text: &str,
    ) {
        let folded = self.fold(channel_name);
        let Some(channel) = self.find_channel(&folded) else {
            return;
        };
        let display = {
            let mut d = channel.data.lock();
            d.topic = if text.is_empty() {
                None
            } else {
                Some(Topic {
                    text: text.to_owned(),
                    set_by: set_by.to_owned(),
                    set_at,
                })
            };
            d.name.clone()
        };
        self.announce_remote_topic(&channel, &folded, &display, source, text);
    }

    /// Tell local members, the history and the registration about a topic a
    /// peer sent and we have set.
    fn announce_remote_topic(
        &self,
        channel: &Arc<ChannelEntry>,
        folded: &str,
        display: &str,
        source: &str,
        text: &str,
    ) {
        let mask = self.remote_source_mask(source);
        let topic = self.remote_event(
            &mask,
            Line::server(&mask)
                .command("TOPIC")
                .param(display)
                .trailing(text)
                .body(),
        );
        crate::deliver::to_channel(channel, &topic, None);
        // Topic bursts (`*` source) restate existing state; only user-driven
        // changes become history events.
        if source != "*" {
            self.record_channel_event(
                folded,
                display,
                &self.remote_source_mask(source),
                crate::history::MessageKind::Topic,
                text.to_owned(),
            );
        }
        self.persist_registered(folded);
    }

    /// Apply the topic of a peer's burst. Both sides burst theirs, so taking
    /// whatever arrives would swap two different topics rather than settle on
    /// one: the one set last wins, and of two set in the same second the
    /// greater text (then setter), which every server works out alike.
    pub fn remote_burst_topic(
        &self,
        peer_sid: &str,
        channel_name: &str,
        set_by: &str,
        set_at: u64,
        text: &str,
    ) -> BurstOutcome {
        let folded = self.fold(channel_name);
        let Some(channel) = self.find_channel(&folded) else {
            return BurstOutcome::Taken;
        };
        let restate = |topic: &Topic, ts: u64, name: &str| {
            BurstOutcome::Settled(crate::s2s::LinkMessage::Stopic {
                ts,
                channel: name.to_owned(),
                source: "*".to_owned(),
                set_by: topic.set_by.clone(),
                set_at: topic.set_at,
                text: topic.text.clone(),
            })
        };
        let theirs = Topic {
            text: text.to_owned(),
            set_by: set_by.to_owned(),
            set_at,
        };
        // Whether the peer compares topics by age alone (TS6): it keeps its
        // own on a tie, so ours has to be newer to win there.
        let by_age = self.links.get(peer_sid).is_some_and(|link| link.ts6);
        // The peer may have dropped the channel since it sent its burst, and
        // come back to it by ours, which has no topic: so it is told of the one
        // we take, if others are in the channel, too.
        let bursting = (self.links.get(peer_sid))
            .is_some_and(|link| !link.ts6 && !link.burst_done.load(Ordering::SeqCst));
        let confirm = bursting && self.has_members_not_behind(&channel, peer_sid);
        let (conflict, ts, name) = {
            let mut d = channel.data.lock();
            let (ts, name) = (d.created_at, d.name.clone());
            let conflict = match &mut d.topic {
                Some(ours) if *ours == theirs => return BurstOutcome::Same,
                Some(ours) if ours.rank() > theirs.rank() => {
                    if by_age && ours.set_at == theirs.set_at {
                        ours.set_at += 1;
                    }
                    return restate(ours, ts, &name);
                }
                Some(_) => true,
                None => confirm,
            };
            // Set under the same lock: a newer topic set in between would be
            // overwritten by this one.
            d.topic = (!text.is_empty()).then(|| theirs.clone());
            (conflict, ts, name)
        };
        self.announce_remote_topic(&channel, &folded, &name, "*", text);
        // The peer took our topic from our burst if it is older than 1.12.
        if conflict {
            restate(&theirs, ts, &name)
        } else {
            BurstOutcome::Taken
        }
    }

    /// Whether a channel has members that are not behind peer `sid`.
    fn has_members_not_behind(&self, channel: &ChannelEntry, sid: &str) -> bool {
        // The routes are looked up without the lock of the channel.
        let sids: HashSet<String> = {
            let d = channel.data.lock();
            if !d.members.is_empty() {
                return true;
            }
            let members = d.remote_members.values();
            members.map(|m| m.server_sid.clone()).collect()
        };
        (sids.iter()).any(|member| self.route_for(member).as_deref() != Some(sid))
    }

    /// Apply the modes of a peer's burst. On a channel only that peer brings,
    /// they are the channel's modes. On one we share already (with the same
    /// timestamp: the older channel has been settled by the `SJOIN`s before),
    /// both sides' modes merge as in TS6: a flag set on either side is set,
    /// the greater key and the higher limit win, and the lists are joined.
    pub fn remote_burst_mode(
        &self,
        peer_sid: &str,
        channel_name: &str,
        ts: u64,
        flags: &str,
        args: &[String],
    ) -> BurstOutcome {
        let Some(channel) = self.find_channel(&self.fold(channel_name)) else {
            return BurstOutcome::Taken;
        };
        // A mode set while we merge would be undone by what we worked out
        // without it, so the merge starts again if the modes have changed, or
        // a `MODE +n` made a setting of what was a default.
        let conflict = loop {
            let (before, untouched, created_at, local, sids) = {
                let d = channel.data.lock();
                let sids: HashSet<String> = d
                    .remote_members
                    .values()
                    .map(|m| m.server_sid.clone())
                    .collect();
                (
                    d.modes.clone(),
                    d.untouched_defaults,
                    d.created_at,
                    !d.members.is_empty(),
                    sids,
                )
            };
            let shared = local
                || sids
                    .iter()
                    .any(|sid| self.route_for(sid).as_deref() != Some(peer_sid));
            if !shared || (ts > 0 && ts != created_at) {
                self.remote_mode(channel_name, "*", ts, flags, args);
                return BurstOutcome::Taken;
            }
            let (flags, args, conflict) = merge_burst_modes(&before, untouched, flags, args);
            if flags.is_empty()
                || self
                    .apply_modes_to(
                        channel_name,
                        "*",
                        ts,
                        &flags,
                        &args,
                        Some((&before, untouched)),
                    )
                    .is_ok()
            {
                break conflict;
            }
        };
        if !conflict {
            return BurstOutcome::Taken;
        }
        let d = channel.data.lock();
        let (flags, args) = d.modes.render(true);
        BurstOutcome::Settled(crate::s2s::LinkMessage::Smode {
            channel: d.name.clone(),
            source: "*".to_owned(),
            ts: d.created_at,
            flags,
            args,
        })
    }

    /// Apply a channel mode change and announce it to local members. `o`/`v`
    /// arguments are network UIDs; they are resolved to local or remote members
    /// here (and rendered as nicks for the announcement).
    ///
    /// Returns what actually applied: the flags, the rendered arguments (nicks,
    /// for the announcement and the history log) and the same arguments in wire
    /// form (UIDs for `o`/`v`, for propagation). A mode can be dropped while a
    /// later one applies — a duplicate ban, an unparseable limit, a target that
    /// left — so a caller that propagates *must* use these, not what it asked
    /// for, or the peer reads the wrong argument for the wrong flag. `None`
    /// means nothing changed (unknown channel, stale TS, or no applicable flag).
    fn apply_mode_change(
        &self,
        channel_name: &str,
        source: &str,
        peer_ts: u64,
        flags: &str,
        args: &[String],
    ) -> Option<AppliedModes> {
        self.apply_modes_to(channel_name, source, peer_ts, flags, args, None)
            .unwrap_or_default()
    }

    /// [`Self::apply_mode_change`], but only while the channel's modes are
    /// still `expected` (the modes and [`ChannelData::untouched_defaults`]),
    /// if given.
    fn apply_modes_to(
        &self,
        channel_name: &str,
        source: &str,
        peer_ts: u64,
        flags: &str,
        args: &[String],
        expected: Option<(&ChannelModes, bool)>,
    ) -> Result<Option<AppliedModes>, ModesChanged> {
        let folded = self.fold(channel_name);
        let Some(channel) = self.find_channel(&folded) else {
            return Ok(None);
        };
        // TS resolution: modes from a *younger* view of the channel are stale —
        // that side lost the netjoin and its modes never applied. (An older
        // view wins and takes the channel's timestamp with it.)
        if peer_ts > 0 {
            if self.channel_ts_wins_over(&channel, peer_ts) {
                return Ok(None);
            }
            self.reconcile_channel_ts(&channel, peer_ts);
        }
        let setter = self.remote_source_nick(source);

        // Pre-resolve argument-consuming modes OUTSIDE the channel lock (the
        // locking rules forbid touching another client's data under it).
        enum Step {
            Bool(char, bool),
            /// Flag, adding, resolved member, display nick, and the UID the
            /// argument arrived as (what peers expect back on the wire).
            Prefix(char, bool, PrefixTarget, String, String),
            Key(bool, Option<String>),
            Limit(bool, Option<usize>),
            List(char, bool, String),
        }
        enum PrefixTarget {
            Local(u64),
            Remote(String),
        }
        let mut steps: Vec<Step> = Vec::new();
        let mut rest = args.iter();
        let mut adding = true;
        for c in flags.chars() {
            match c {
                '+' => adding = true,
                '-' => adding = false,
                'o' | 'v' => {
                    let Some(uid) = rest.next() else { continue };
                    if let Some(id) = self.local_id_of_uid(uid) {
                        if let Some(entry) = self.by_id.get(&id) {
                            steps.push(Step::Prefix(
                                c,
                                adding,
                                PrefixTarget::Local(id),
                                entry.nick(),
                                uid.clone(),
                            ));
                        }
                    } else if let Some(user) = self.remote_user_by_uid(uid) {
                        steps.push(Step::Prefix(
                            c,
                            adding,
                            PrefixTarget::Remote(uid.clone()),
                            user.nick,
                            uid.clone(),
                        ));
                    }
                }
                'k' => {
                    let key = if adding {
                        match rest.next() {
                            Some(key) => Some(key.clone()),
                            None => continue,
                        }
                    } else {
                        None
                    };
                    steps.push(Step::Key(adding, key));
                }
                'l' => {
                    let limit = if adding {
                        match rest.next().and_then(|v| v.parse::<usize>().ok()) {
                            Some(limit) => Some(limit),
                            None => continue,
                        }
                    } else {
                        None
                    };
                    steps.push(Step::Limit(adding, limit));
                }
                'b' | 'e' | 'I' => {
                    let Some(mask) = rest.next() else { continue };
                    steps.push(Step::List(c, adding, mask.clone()));
                }
                other => {
                    if BOOL_MODES.iter().any(|m| m.letter == other) {
                        steps.push(Step::Bool(other, adding));
                    }
                }
            }
        }

        let mut accum = ModeAccum::default();
        let mut applied_args: Vec<String> = Vec::new();
        let mut wire_args: Vec<String> = Vec::new();
        let display = {
            let mut d = channel.data.lock();
            if expected.is_some_and(|(modes, untouched)| {
                *modes != d.modes || untouched != d.untouched_defaults
            }) {
                return Err(ModesChanged);
            }
            for step in steps {
                match step {
                    Step::Bool(c, adding) => {
                        // A modeless (`+`) channel has no settable modes, and
                        // `+a` is only meaningful on a server-local channel —
                        // a peer cannot impose either (RFC 2811).
                        if !bool_mode_allowed(&d.name, c) {
                            continue;
                        }
                        if let Some(bm) = BOOL_MODES.iter().find(|m| m.letter == c) {
                            (bm.set)(&mut d.modes, adding);
                            if (bm.get)(&ChannelModes::default()) {
                                d.untouched_defaults = false;
                            }
                            accum.push(adding, c);
                        }
                    }
                    Step::Prefix(c, adding, target, nick, uid) => {
                        let prefix = match target {
                            PrefixTarget::Local(id) => {
                                d.members.get_mut(&id).map(|m| &mut m.prefix)
                            }
                            PrefixTarget::Remote(uid) => {
                                d.remote_members.get_mut(&uid).map(|m| &mut m.prefix)
                            }
                        };
                        if let Some(prefix) = prefix {
                            if c == 'o' {
                                prefix.op = adding;
                            } else {
                                prefix.voice = adding;
                            }
                            accum.push(adding, c);
                            applied_args.push(nick);
                            wire_args.push(uid);
                        }
                    }
                    Step::Key(adding, key) => {
                        d.modes.key = key.clone();
                        accum.push(adding, 'k');
                        // `-k` announces `*` but carries no argument on the wire.
                        if let Some(key) = key {
                            applied_args.push(key.clone());
                            wire_args.push(key);
                        } else {
                            applied_args.push("*".to_owned());
                        }
                    }
                    Step::Limit(adding, limit) => {
                        d.modes.limit = limit;
                        accum.push(adding, 'l');
                        if let Some(limit) = limit {
                            applied_args.push(limit.to_string());
                            wire_args.push(limit.to_string());
                        }
                    }
                    Step::List(c, adding, mask) => {
                        let list = match c {
                            'b' => &mut d.bans,
                            'e' => &mut d.exceptions,
                            _ => &mut d.invex,
                        };
                        // A duplicate add or an absent removal applies nothing;
                        // only mirror the argument when it really landed.
                        let before = applied_args.len();
                        apply_list_mode(
                            list,
                            adding,
                            mask,
                            &setter,
                            &mut accum,
                            &mut applied_args,
                            c,
                            ListChanger::Server,
                        );
                        wire_args.extend_from_slice(&applied_args[before..]);
                    }
                }
            }
            d.name.clone()
        };
        if accum.is_empty() {
            return Ok(None);
        }
        self.bot_lists.modes_changed(&accum.flags);
        let mask = self.remote_source_mask(source);
        for (flags, args) in mode_lines(&display, &accum.flags, &applied_args) {
            let mut line = Line::server(&mask)
                .command("MODE")
                .param(&display)
                .param(&flags);
            for arg in args {
                line = line.param(arg);
            }
            let event = self.remote_event(&mask, line.body());
            crate::deliver::to_channel(&channel, &event, None);
        }
        self.persist_registered(&folded);
        Ok(Some((accum.flags, applied_args, wire_args)))
    }

    /// Apply a channel mode change relayed over S2S. Mode bursts (`*` source)
    /// restate existing state; only user-driven changes become history events.
    pub fn remote_mode(
        &self,
        channel_name: &str,
        source: &str,
        peer_ts: u64,
        flags: &str,
        args: &[String],
    ) {
        let Some((applied_flags, applied_args, _wire)) =
            self.apply_mode_change(channel_name, source, peer_ts, flags, args)
        else {
            return;
        };
        if source == "*" {
            return;
        }
        let folded = self.fold(channel_name);
        let display = self
            .find_channel(&folded)
            .map_or_else(|| channel_name.to_owned(), |c| c.data.lock().name.clone());
        self.record_channel_event(
            &folded,
            &display,
            &self.remote_source_mask(source),
            crate::history::MessageKind::Mode,
            mode_text(&applied_flags, &applied_args),
        );
    }

    /// Apply a kick relayed over S2S: remove the target (local or remote) from
    /// the channel and announce the KICK to local members (including a local
    /// target, which sees its own kick).
    pub fn remote_kick(&self, channel_name: &str, source: &str, target_uid: &str, reason: &str) {
        let folded = self.fold(channel_name);
        let Some(channel) = self.find_channel(&folded) else {
            return;
        };
        let mask = self.remote_source_mask(source);
        if let Some(id) = self.local_id_of_uid(target_uid) {
            let Some(target) = self.by_id.get(&id).map(|e| e.clone()) else {
                return;
            };
            let (display, is_member, quiet, anonymous) = {
                let d = channel.data.lock();
                let member = d.has_member(id);
                (d.name.clone(), member, d.modes.quiet, d.modes.anonymous)
            };
            if !is_member {
                return;
            }
            let kick = |who: &str| {
                self.remote_event(
                    &mask,
                    Line::server(&mask)
                        .command("KICK")
                        .param(&display)
                        .param(who)
                        .trailing(reason)
                        .body(),
                )
            };
            let nick = target.nick();
            // As for a `KICK` here: the others do not learn who it was.
            if !quiet {
                let who = if anonymous { ANONYMOUS.0 } else { &nick };
                crate::deliver::to_channel(&channel, &kick(who), Some(id));
            }
            self.record_channel_event(
                &folded,
                &display,
                &mask,
                crate::history::MessageKind::Kick,
                format!("{} {reason}", target.nick()),
            );
            channel.data.lock().members.remove(&id);
            target.data.lock().channels.remove(&folded);
            // Once it is out: it may join again at once.
            crate::deliver::to_client(&target, &kick(&nick));
        } else {
            let (removed, display) = {
                let mut d = channel.data.lock();
                (d.remote_members.remove(target_uid), d.name.clone())
            };
            let Some(member) = removed else {
                return;
            };
            if let Some(mut set) = self.remote_channels.get_mut(target_uid) {
                set.remove(&folded);
            }
            let kick = self.remote_event(
                &mask,
                Line::server(&mask)
                    .command("KICK")
                    .param(&display)
                    .param(&member.nick)
                    .trailing(reason)
                    .body(),
            );
            crate::deliver::to_channel(&channel, &kick, None);
            self.record_channel_event(
                &folded,
                &display,
                &mask,
                crate::history::MessageKind::Kick,
                format!("{} {reason}", member.nick),
            );
        }
        self.bot_lists.touch();
        self.reap_channel(&folded);
    }

    /// Apply a remote user's away-state change and announce it to local
    /// co-members with `away-notify`.
    pub fn remote_away(&self, uid: &str, reason: Option<&str>) {
        let Some(folded) = self.remote_by_uid.get(uid).map(|f| f.clone()) else {
            return;
        };
        let user = {
            let Some(mut user) = self.remote_users.get_mut(&folded) else {
                return;
            };
            user.away = reason.map(str::to_owned);
            user.clone()
        };
        let mut line = Line::user(&user.nick, &user.user, &user.host).command("AWAY");
        if let Some(reason) = reason {
            line = line.trailing(reason);
        }
        let line = self.remote_user_event(&user, line.body());
        self.announce_to_remote_comembers(uid, &line, crate::cap::Cap::AwayNotify);
    }

    /// Apply a remote user's login-state change and announce it to local
    /// co-members with `account-notify`.
    pub fn remote_account(&self, uid: &str, account: Option<&str>) {
        let Some(folded) = self.remote_by_uid.get(uid).map(|f| f.clone()) else {
            return;
        };
        let (user, before) = {
            let Some(mut user) = self.remote_users.get_mut(&folded) else {
                return;
            };
            let before = std::mem::replace(&mut user.account, account.map(str::to_owned));
            (user.clone(), before)
        };
        let line = self.remote_user_event(
            &user,
            Line::user(&user.nick, &user.user, &user.host)
                .command("ACCOUNT")
                .param(account.unwrap_or("*"))
                .body(),
        );
        self.announce_to_remote_comembers(uid, &line, crate::cap::Cap::AccountNotify);
        // Their metadata is the account's profile, so it changed as well.
        let profile = |account: Option<&str>| {
            account.map_or_else(Default::default, |a| self.accounts.profile(a))
        };
        self.announce_remote_user_profile(
            uid,
            &user.nick,
            &profile(before.as_deref()),
            &profile(account),
        );
    }

    /// Send `bytes` to every local client that shares a channel with the remote
    /// user `uid` and has negotiated `cap` (deduped). Clients monitoring the
    /// nick with `extended-monitor` (plus `cap`) hear about it too, even
    /// without a shared channel.
    fn announce_to_remote_comembers(
        &self,
        uid: &str,
        event: &crate::deliver::Event,
        cap: crate::cap::Cap,
    ) {
        let mut notified: HashSet<u64> = HashSet::new();
        for channel in self.remote_membership_channels(uid) {
            for (entry, _) in channel.member_snapshot() {
                if entry.caps().has(cap) && notified.insert(entry.id) {
                    crate::deliver::to_client(&entry, event);
                }
            }
        }
        let Some(folded) = self.remote_by_uid.get(uid).map(|f| f.clone()) else {
            return;
        };
        let Some(watchers) = self.monitors.get(&folded).map(|s| s.clone()) else {
            return;
        };
        for id in watchers {
            if notified.contains(&id) {
                continue;
            }
            if let Some(watcher) = self.by_id.get(&id) {
                let caps = watcher.caps();
                if caps.has(crate::cap::Cap::ExtendedMonitor) && caps.has(cap) {
                    crate::deliver::to_client(&watcher, event);
                }
            }
        }
    }

    /// Deliver a channel message relayed from `origin_sid` to local members and
    /// forward to any other peers with members (loop-free for a link tree).
    #[allow(clippy::too_many_arguments)]
    pub fn deliver_channel_message(
        &self,
        origin_sid: &str,
        source: &str,
        channel_name: &str,
        notice: bool,
        msgid: Option<String>,
        time_ms: Option<u64>,
        tags: Option<String>,
        text: &str,
    ) {
        // A relayed STATUSMSG target keeps its `@`/`+` sigil on the wire.
        let (status, base_name) = match channel_name.split_at_checked(1) {
            Some(("@", rest)) => (Some(true), rest),
            Some(("+", rest)) => (Some(false), rest),
            _ => (None, channel_name),
        };
        let folded = self.fold(base_name);
        let Some(channel) = self.find_channel(&folded) else {
            return;
        };
        let sealed = tags.as_deref().and_then(crate::e2ee::sealed_value);
        // Another server (an older one, or a TS6 one) may let through what is
        // not allowed here: it is not kept, shown or passed on.
        if sealed.is_none()
            && self.server_source_sid(source).is_none()
            && self.channel_requires_encryption(&channel)
        {
            tracing::debug!(channel = %base_name, "dropping a plaintext message from another server");
            return;
        }
        let source_nick = source.split('!').next().unwrap_or(source);
        // Server-originated output (another node's plugin) does not re-enter the
        // hooks — the same rule that keeps a plugin from feeding itself locally,
        // held across the link tree so two plugins cannot ping-pong.
        let from_server = self.server_source_sid(source).is_some();
        // Relayed messages pass the same plugin policy as local ones; a block
        // also stops the onward relay so the whole (sub)tree stays consistent,
        // and a rewrite travels onward so every server shows the same text.
        let plugin_replacement = match self.plugins().filter(|_| !from_server) {
            Some(host) => {
                let outcome = host.on_channel_message(source_nick, base_name, text);
                self.apply_plugin_actions(outcome.actions);
                if outcome.verdict == crate::plugin::Verdict::Block {
                    return;
                }
                outcome.replacement
            }
            None => None,
        };
        // A plugin's rewrite fits the frame (`:<source> <COMMAND> <target> :`).
        let text = match plugin_replacement.as_deref() {
            Some(replacement) => crate::command::truncate_to(
                replacement,
                crate::history::line_text_max(
                    source.len(),
                    if notice { "NOTICE" } else { "PRIVMSG" },
                    channel_name.len(),
                ),
            ),
            None => text,
        };
        let text = sealed.map_or(text, |_| crate::e2ee::FALLBACK_TEXT);
        let display = channel.data.lock().name.clone();
        let (account, bot, oper, sender) = self.remote_source_meta(source);
        let push_account = account.clone();
        // Keep the origin's msgid/time when the wire carried them, so the
        // message is identical on every server (cross-server msgid refs).
        let msgid = msgid.unwrap_or_else(|| self.history.next_msgid());
        let now_ms = time_ms.unwrap_or_else(now_millis);
        // Record for chathistory so replay works for S2S traffic too. STATUSMSG
        // stays out of the shared history (it would replay to non-holders).
        if status.is_none() {
            self.record_channel_history(
                &folded,
                Some(&channel),
                Arc::new(crate::history::StoredMessage {
                    withheld_from: None,
                    tags: crate::history::kept_tags(tags.as_deref()),
                    bot,
                    msgid: msgid.clone(),
                    time_ms: now_ms,
                    source: source.to_owned(),
                    account: account.clone(),
                    kind: if notice {
                        crate::history::MessageKind::Notice
                    } else {
                        crate::history::MessageKind::PrivMsg
                    },
                    target: display.clone(),
                    text: crate::e2ee::stored_text(text, sealed),
                }),
            );
        }
        let command = if notice { "NOTICE" } else { "PRIVMSG" };
        let wire_target = match status {
            Some(true) => format!("@{display}"),
            Some(false) => format!("+{display}"),
            None => display.clone(),
        };
        // Route through Event so recipients get the `@time`/`@msgid`/`@account`
        // tags they negotiated, matching locally-originated channel messages.
        let body = format!(":{source} {command} {wire_target} :{text}");
        let mut event = crate::deliver::Event::new(body)
            .with_time(format_server_time(now_ms))
            .with_account(account)
            .with_sender(sender)
            .with_msgid(msgid.clone())
            .with_bot(bot)
            .with_oper(oper);
        if let Some(tags) = tags.clone() {
            event = event.with_client_tags(tags);
        }
        match status {
            Some(op_only) => crate::deliver::to_channel_status(&channel, &event, op_only, None),
            None => crate::deliver::to_channel(&channel, &event, None),
        }
        if status.is_none() && !notice && crate::webpush::pushable(text) {
            self.push_mentions(&channel, &event, text, None, push_account.as_deref());
        }
        self.relay_channel_message(
            source,
            &wire_target,
            notice,
            Some(msgid),
            Some(now_ms),
            tags,
            text,
            Some(origin_sid),
        );
    }

    /// Relay a channel message to each peer that has a member (except `origin`).
    #[allow(clippy::too_many_arguments)]
    pub fn relay_channel_message(
        &self,
        source: &str,
        channel_name: &str,
        notice: bool,
        msgid: Option<String>,
        time_ms: Option<u64>,
        tags: Option<String>,
        text: &str,
        origin_sid: Option<&str>,
    ) {
        // Resolve each member's server to the directly-connected peer that
        // routes it (multi-hop), deduping so a peer fronting several servers
        // gets exactly one copy.
        let Some(peers) = self.channel_link_peers(channel_name) else {
            return;
        };
        self.relay_channel_message_to(
            &peers,
            source,
            channel_name,
            notice,
            msgid,
            time_ms,
            tags,
            text,
            origin_sid,
        );
    }

    /// [`Self::relay_channel_message`] to the peers `peers` found already.
    #[allow(clippy::too_many_arguments)]
    pub fn relay_channel_message_to(
        &self,
        peers: &HashSet<String>,
        source: &str,
        channel_name: &str,
        notice: bool,
        msgid: Option<String>,
        time_ms: Option<u64>,
        tags: Option<String>,
        text: &str,
        origin_sid: Option<&str>,
    ) {
        let bytes = crate::s2s::LinkMessage::ChanMessage {
            source: source.to_owned(),
            channel: channel_name.to_owned(),
            notice,
            msgid,
            time_ms,
            tags,
            text: text.to_owned(),
        }
        .to_line();
        for peer in peers {
            if Some(peer.as_str()) == origin_sid {
                continue;
            }
            self.send_to_link(peer, bytes.clone());
        }
    }

    /// Full teardown for a departing client: remove it from every channel it is
    /// in, broadcast a single `QUIT` to everyone who shared a channel with it,
    /// and release its nickname.
    pub fn disconnect(&self, entry: &Arc<ClientEntry>, reason: &str) {
        let (nick, user, host, account, channels, registered) = {
            let mut d = entry.data.lock();
            (
                d.nick.clone(),
                d.user.clone(),
                d.host.clone(),
                d.account.clone(),
                {
                    let channels = std::mem::take(&mut d.channels);
                    if d.of_server {
                        d.gone_from
                            .get_or_insert_default()
                            .extend(channels.iter().cloned());
                    }
                    channels
                },
                d.registered,
            )
        };

        if registered {
            // Observe-only plugin hook: a registered client is going away
            // (QUIT, connection drop, or KILL alike). Cannot be vetoed.
            if let Some(plugins) = self.plugins() {
                let outcome = plugins.on_quit(&nick, reason);
                self.apply_plugin_actions(outcome.actions);
            }
            let realname = entry.data.lock().realname.clone();
            self.record_whowas(&nick, &user, &host, &realname);
            // A single QUIT to everyone who shared a channel (deduped), rendered
            // per recipient so `server-time`/`account-tag` recipients get tags.
            let body = Line::user(&nick, &user, &host)
                .command("QUIT")
                .trailing(reason)
                .body();
            let quit = crate::deliver::Event::new(body)
                .with_time(format_server_time(now_millis()))
                .with_account(account);
            let mut notified: HashSet<u64> = HashSet::new();
            notified.insert(entry.id);
            for folded in &channels {
                if let Some(channel) = self.find_channel(folded) {
                    let display = {
                        let mut data = channel.data.lock();
                        data.members.remove(&entry.id);
                        if data.modes.anonymous && !data.modes.quiet {
                            // RFC 2811 `+a`: a QUIT would unmask the member,
                            // so the others see an anonymous PART instead.
                            let (n, u, h) = ANONYMOUS;
                            let part = crate::deliver::Event::new(
                                Line::user(n, u, h).command("PART").param(&data.name).body(),
                            )
                            .with_time(format_server_time(now_millis()));
                            for member in data.members.values() {
                                member.entry.send(part.render_for(member.entry.caps()));
                            }
                        } else if !data.modes.quiet {
                            for member in data.members.values() {
                                if notified.insert(member.entry.id) {
                                    member.entry.send(quit.render_for(member.entry.caps()));
                                }
                            }
                        }
                        data.name.clone()
                    };
                    // draft/event-playback: the quit appears in each shared
                    // channel's history.
                    self.record_channel_event(
                        folded,
                        &display,
                        &format!("{nick}!{user}@{host}"),
                        crate::history::MessageKind::Quit,
                        reason.to_owned(),
                    );
                }
                self.reap_channel(folded);
            }
        }

        // A departing service leaves the service registry.
        if entry.data.lock().service {
            self.services.remove(&self.fold(&nick));
        }

        // Drop the id index entry (ids are monotonic and never reused).
        self.by_id.remove(&entry.id);
        self.touch_bots_if(entry.data.lock().bot);

        // MONITOR: tell watchers this nick went offline, and drop this client's
        // own watches from the reverse index.
        if registered && !nick.is_empty() && nick != "*" {
            self.monitor_offline(&nick);
        }
        let watched: Vec<String> = {
            let d = entry.data.lock();
            d.monitor.iter().cloned().collect()
        };
        for folded in watched {
            self.monitor_unwatch(&folded, entry.id);
        }

        if !nick.is_empty() && nick != "*" {
            let folded = self.fold(&nick);
            // Only release the nick if we still own it (guard against a race
            // where another client already reclaimed it).
            if self.clients.get(&folded).is_some_and(|r| r.id == entry.id) {
                self.release_nick(&folded);
            }
        }
    }
}

/// A server-forced nick change, applied by the client's own connection task.
#[derive(Debug, Clone)]
pub struct ForcedNick {
    /// The nick to switch to; `None` picks a fresh guest nick.
    pub nick: Option<String>,
    /// Why, told to the client in a NOTICE.
    pub reason: String,
    /// After the rename, hand the freed nick to this client (an account
    /// owner reclaiming its reserved nick).
    pub handoff: Option<(Arc<ClientEntry>, String)>,
}

/// A connected client: its outbound mailbox plus mutable identity/state.
#[derive(Debug)]
pub struct ClientEntry {
    /// Unique, stable connection id.
    pub id: u64,
    mailbox: Mailbox,
    /// The capabilities deliveries to this entry are *rendered* with: this
    /// connection's own, plus — for a multiclient user — those of every
    /// attached connection (each then gets only the tags it negotiated).
    /// Read lock-free on the broadcast hot path.
    caps: AtomicU64,
    /// The capabilities this connection itself negotiated.
    own_caps: AtomicU64,
    /// Whether this connection gets `CAP NEW`/`CAP DEL` (it requested
    /// `cap-notify`, or negotiated with `CAP LS 302`, which implies it).
    pub cap_notify: AtomicBool,
    /// Multiclient: other connections attached to this user (their own
    /// entries, never in the nick map). Empty for an ordinary client.
    attached: Mutex<Vec<Arc<ClientEntry>>>,
    /// Fast path: whether `attached` is non-empty (checked before locking it
    /// on every delivery).
    has_attached: AtomicBool,
    /// Multiclient: whether this entry's own connection is still open.
    primary_alive: AtomicBool,
    /// Multiclient: Unix time the last connection left (always-on), 0 while
    /// any is connected.
    detached_at: AtomicU64,
    /// The away state was set automatically when the last connection left.
    pub auto_away: AtomicBool,
    /// KILL/K-Line/G-Line: the user is going away for good, always-on or not.
    killed: AtomicBool,
    /// The user has been torn down (QUIT sent, nick released) — makes
    /// [`Server::teardown_user`] idempotent across a user's connections.
    torn_down: AtomicBool,
    /// Set when a send is dropped because the SendQ was full.
    overflow: AtomicBool,
    /// Notified when the connection must be torn down (SendQ overflow, KILL,
    /// K-Line). The reason is stored in `kill_reason`.
    pub kill: Notify,
    /// Why the connection is being killed (first writer wins).
    kill_reason: Mutex<Option<String>>,
    /// Woken to have the connection's own task apply a server-forced nick
    /// change (reservation grace expiry, owner reclaim) through the normal
    /// NICK path — see [`ClientEntry::force_nick`].
    pub nudge: Notify,
    forced_nick: Mutex<Option<ForcedNick>>,
    /// What services want of this client's login (`Some(None)`: a logout).
    services_login: Mutex<Option<Option<String>>>,
    forced_logout: AtomicBool,
    /// Which commands this connection was told it can use (see
    /// [`Server::sync_commands`]); `None` before the first list.
    pub(crate) commands_told: Mutex<Option<u128>>,
    /// When this connection last sent a command (Unix seconds). The user's
    /// `last_active` is that of all its connections.
    pub last_command: AtomicU64,
    /// Orders the user's identity against its multiline messages: held by
    /// a nick change and by a batch from its first line to its relay, so
    /// linked servers get the batch under the source they still know.
    identity_order: Mutex<()>,
    /// The bots its connections were told of (`obby.world/channel-bots`), by
    /// uid. Held while telling them; lock it before `data`.
    pub bots_shown: Mutex<HashMap<String, crate::botlist::Told>>,
    /// Mutable client state; lock briefly, never across an `.await`.
    pub data: Mutex<ClientData>,
}

impl ClientEntry {
    /// Hold the user's identity (its nick) still: a nick change waits until
    /// a multiline message being sent has gone to linked servers, all of it
    /// under the source it started with, before the change goes to them.
    /// Taken before [`Server::history_order`], never after it.
    pub fn identity_order(&self) -> parking_lot::MutexGuard<'_, ()> {
        self.identity_order.lock()
    }

    /// Whether [`Self::identity_order`] is held (for tests).
    #[doc(hidden)]
    #[must_use]
    pub fn identity_order_is_held(&self) -> bool {
        self.identity_order.is_locked()
    }

    /// Create a client entry and its paired mailbox receiver, with a SendQ of
    /// `sendq` queued lines.
    pub fn new(id: u64, host: String, sendq: usize) -> (Arc<Self>, MailboxRx) {
        let (tx, rx) = mpsc::channel(sendq.max(1));
        let entry = Arc::new(Self {
            id,
            mailbox: tx,
            caps: AtomicU64::new(0),
            own_caps: AtomicU64::new(0),
            cap_notify: AtomicBool::new(false),
            attached: Mutex::new(Vec::new()),
            has_attached: AtomicBool::new(false),
            identity_order: Mutex::new(()),
            primary_alive: AtomicBool::new(true),
            detached_at: AtomicU64::new(0),
            auto_away: AtomicBool::new(false),
            killed: AtomicBool::new(false),
            torn_down: AtomicBool::new(false),
            overflow: AtomicBool::new(false),
            kill: Notify::new(),
            kill_reason: Mutex::new(None),
            nudge: Notify::new(),
            forced_nick: Mutex::new(None),
            services_login: Mutex::new(None),
            forced_logout: AtomicBool::new(false),
            bots_shown: Mutex::default(),
            commands_told: Mutex::new(None),
            last_command: AtomicU64::new(now_unix()),
            data: Mutex::new(ClientData::new(host)),
        });
        (entry, rx)
    }

    /// Record a teardown reason (first one wins) and wake the reader task.
    fn signal_kill(&self, reason: &str) {
        let mut slot = self.kill_reason.lock();
        if slot.is_none() {
            *slot = Some(reason.to_owned());
        }
        drop(slot);
        self.kill.notify_one();
    }

    /// Force this user off the server with `reason` (KILL / K-Line): every
    /// connection closes, and an always-on session ends too. Any bytes
    /// already queued are flushed before each socket closes.
    pub fn request_kill(&self, reason: &str) {
        self.killed.store(true, Ordering::SeqCst);
        self.signal_kill(reason);
        for conn in self.attached.lock().iter() {
            conn.signal_kill(reason);
        }
    }

    /// Close only this entry's own (primary) connection with `reason`: the
    /// user stays through any other attached device (or as an always-on
    /// session). `false` when that connection has closed already.
    pub fn close_primary(&self, reason: &str) -> bool {
        if !self.primary_alive.load(Ordering::SeqCst) {
            return false;
        }
        self.signal_kill(reason);
        true
    }

    /// Whether the user is on its way out or gone: killed, or torn down.
    #[must_use]
    pub(crate) fn has_ended(&self) -> bool {
        self.was_killed() || self.torn_down.load(Ordering::SeqCst)
    }

    /// Whether the user was killed (as opposed to a connection dropping).
    #[must_use]
    pub fn was_killed(&self) -> bool {
        self.killed.load(Ordering::SeqCst)
    }

    /// Ask the connection's task to change this client's nick (a server
    /// action: no plugin veto, no hold check). The latest request wins.
    pub fn force_nick(&self, forced: ForcedNick) {
        *self.forced_nick.lock() = Some(forced);
        self.nudge.notify_one();
    }

    /// Whether a forced logout is pending (not yet taken by the session).
    #[must_use]
    pub fn logout_pending(&self) -> bool {
        self.forced_logout.load(Ordering::SeqCst)
    }

    /// Ask the connection's task to log this client out if its login has
    /// `ended` (its account was dropped or changed underneath it). Looked at
    /// and asked in one step: the request is for that login only, see
    /// [`Self::log_in`]. Returns whether it was asked.
    pub(crate) fn force_logout_if(&self, ended: impl FnOnce(&ClientData) -> bool) -> bool {
        let data = self.data.lock();
        let ended = data.account.is_some() && ended(&data);
        if ended {
            self.forced_logout.store(true, Ordering::SeqCst);
            self.nudge.notify_one();
        }
        ended
    }

    /// This client is logged in with `login` now, if that `still_holds`;
    /// otherwise nothing changes. A logout still pending was for the login
    /// before. Looked at and logged in in one step: whoever ends the account
    /// after this finds the login ([`Self::force_logout_if`]). Returns whether
    /// it is logged in.
    pub(crate) fn log_in(&self, login: Login, still_holds: impl FnOnce(&Login) -> bool) -> bool {
        let mut data = self.data.lock();
        if !still_holds(&login) {
            return false;
        }
        data.account = Some(login.account);
        data.account_key = login.key;
        data.services_account = false;
        data.login_began = login.began;
        self.forced_logout.store(false, Ordering::SeqCst);
        true
    }

    /// Ask the connection's task to log this client in to an account of
    /// services, or out of it. The latest request wins.
    pub(crate) fn request_services_login(&self, account: Option<String>) {
        *self.services_login.lock() = Some(account);
        self.nudge.notify_one();
    }

    /// Do what services asked for last. Returns the account the client has
    /// now if that changed. A login to an account of this network is the
    /// user's own doing, and stays.
    pub(crate) fn take_services_login(&self) -> Option<Option<String>> {
        let account = self.services_login.lock().take()?;
        let mut data = self.data.lock();
        let own = data.account.is_some() && !data.services_account;
        if own || data.account == account {
            return None;
        }
        data.services_account = account.is_some();
        data.account.clone_from(&account);
        data.account_key = None;
        Some(account)
    }

    /// Take a pending forced logout: whether there was one, and the client is
    /// not logged in any more.
    pub(crate) fn take_forced_logout(&self) -> bool {
        let mut data = self.data.lock();
        let due = self.forced_logout.swap(false, Ordering::SeqCst) && data.account.is_some();
        if due {
            data.account = None;
            data.account_key = None;
            data.services_account = false;
        }
        due
    }

    /// Take a pending forced nick change, if any.
    #[must_use]
    pub fn take_forced_nick(&self) -> Option<ForcedNick> {
        self.forced_nick.lock().take()
    }

    /// Take the recorded teardown reason, if any.
    #[must_use]
    pub fn take_kill_reason(&self) -> Option<String> {
        self.kill_reason.lock().take()
    }

    /// The capabilities deliveries to this entry are rendered with
    /// (lock-free). For an ordinary client these are its negotiated caps.
    #[must_use]
    pub fn caps(&self) -> CapSet {
        CapSet::from_bits(self.caps.load(Ordering::Relaxed))
    }

    /// The capabilities this connection itself negotiated.
    #[must_use]
    pub fn own_caps(&self) -> CapSet {
        CapSet::from_bits(self.own_caps.load(Ordering::Relaxed))
    }

    /// Replace this connection's negotiated capabilities.
    pub fn set_caps(&self, caps: CapSet) {
        self.own_caps.store(caps.bits(), Ordering::Relaxed);
        self.recompute_caps();
    }

    /// Recompute the rendering caps: own ∪ every attached connection's.
    pub fn recompute_caps(&self) {
        let mut bits = self.own_caps.load(Ordering::Relaxed);
        for conn in self.attached.lock().iter() {
            bits |= conn.own_caps.load(Ordering::Relaxed);
        }
        self.caps.store(bits, Ordering::Relaxed);
    }

    /// Multiclient: attach another connection to this user.
    pub fn attach(&self, conn: Arc<ClientEntry>) {
        self.attached.lock().push(conn);
        self.has_attached.store(true, Ordering::SeqCst);
        self.detached_at.store(0, Ordering::SeqCst);
        self.recompute_caps();
    }

    /// Multiclient: detach a connection; returns how many remain live.
    pub fn detach(&self, conn_id: u64) -> usize {
        {
            let mut attached = self.attached.lock();
            attached.retain(|c| c.id != conn_id);
            self.has_attached
                .store(!attached.is_empty(), Ordering::SeqCst);
        }
        self.recompute_caps();
        self.live_connections()
    }

    /// Multiclient: the user's own connection has closed.
    pub fn mark_primary_closed(&self) -> usize {
        self.primary_alive.store(false, Ordering::SeqCst);
        // Its caps no longer need rendering.
        self.own_caps.store(0, Ordering::Relaxed);
        self.recompute_caps();
        self.live_connections()
    }

    /// Open connections serving this user.
    #[must_use]
    pub fn live_connections(&self) -> usize {
        usize::from(self.primary_alive.load(Ordering::SeqCst)) + self.attached.lock().len()
    }

    /// Every open connection serving this user: its own (if open) and the
    /// attached ones.
    #[must_use]
    pub fn connections(self: &Arc<Self>) -> Vec<Arc<ClientEntry>> {
        let mut all = Vec::new();
        if self.primary_alive.load(Ordering::SeqCst) {
            all.push(self.clone());
        }
        all.extend(self.attached.lock().iter().cloned());
        all
    }

    /// When the last connection left (always-on), as Unix seconds; `None`
    /// while one is connected.
    #[must_use]
    pub fn detached_since(&self) -> Option<u64> {
        let at = self.detached_at.load(Ordering::SeqCst);
        (at > 0).then_some(at)
    }

    /// Record that the last connection just left.
    pub fn mark_detached(&self) {
        self.detached_at.store(now_unix(), Ordering::SeqCst);
    }

    /// How many more lines this connection's queue takes right now.
    #[must_use]
    pub fn send_room(&self) -> usize {
        self.mailbox.capacity()
    }

    /// Queue bytes on this connection only, waiting for room instead of
    /// counting a full queue as a stalled client: for a long reply streamed
    /// in the background. It leaves a quarter of the queue free, so the
    /// live traffic that arrives meanwhile (messages, PINGs) still fits and
    /// a slow but reading client is not taken for one that overflowed.
    /// `false` once the connection is gone.
    pub async fn send_direct_wait(&self, bytes: Bytes) -> bool {
        let headroom = self.mailbox.max_capacity() / 4;
        let mut item = Outbound::Line(bytes);
        loop {
            if self.mailbox.is_closed() {
                return false;
            }
            if self.mailbox.capacity() > headroom {
                match self.mailbox.try_send(item) {
                    Ok(()) => return true,
                    // Live traffic took the room first: wait again.
                    Err(mpsc::error::TrySendError::Full(back)) => item = back,
                    Err(mpsc::error::TrySendError::Closed(_)) => return false,
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// [`ClientEntry::send_direct`], saying whether the bytes were queued
    /// (not when the connection is closed or its SendQ overflowed).
    pub fn try_send_direct(&self, bytes: Bytes) -> bool {
        match self.mailbox.try_send(Outbound::Line(bytes)) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.overflow.store(true, Ordering::Relaxed);
                self.signal_kill("SendQ exceeded");
                false
            }
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        }
    }

    /// Queue bytes on *this connection only* (direct replies: numerics,
    /// labeled responses) — never fanned out to a multiclient user's other
    /// devices.
    pub fn send_direct(&self, bytes: Bytes) {
        match self.mailbox.try_send(Outbound::Line(bytes)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.overflow.store(true, Ordering::Relaxed);
                self.signal_kill("SendQ exceeded");
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// Queue bytes for delivery to the user. If the SendQ is full the
    /// client is too slow: mark the overflow and signal teardown (the
    /// classic SendQ guard, §4.1). A multiclient user's attached connections
    /// each receive a copy, reduced to the tags they negotiated.
    pub fn send(&self, bytes: Bytes) {
        // With attached connections the line was rendered for the union of
        // their caps: every connection, the primary too, gets only the tags
        // it negotiated itself.
        let attached = self.has_attached.load(Ordering::Relaxed);
        if attached {
            for conn in self.attached.lock().iter() {
                conn.send_direct(crate::deliver::filter_tags(&bytes, conn.own_caps()));
            }
        }
        if self.primary_alive.load(Ordering::Relaxed) {
            if attached {
                self.send_direct(crate::deliver::filter_tags(&bytes, self.own_caps()));
            } else {
                self.send_direct(bytes);
            }
        }
    }

    /// Whether other connections are attached to this user (multiclient).
    #[must_use]
    pub fn has_attached(&self) -> bool {
        self.has_attached.load(Ordering::Relaxed)
    }

    /// Call `f` with every open connection serving this user: the attached
    /// ones, then its own. Each is its own entry, so `f` sees the
    /// capabilities that connection negotiated ([`Self::own_caps`]) and
    /// queues on it alone ([`Self::send_direct`]).
    pub fn for_each_connection(&self, mut f: impl FnMut(&ClientEntry)) {
        if self.has_attached.load(Ordering::Relaxed) {
            for conn in self.attached.lock().iter() {
                f(conn);
            }
        }
        if self.primary_alive.load(Ordering::Relaxed) {
            f(self);
        }
    }

    /// Queue a built line for delivery.
    pub fn send_line(&self, line: Line) {
        self.send(line.build());
    }

    /// [`ClientEntry::send`], saying whether some connection queued the
    /// bytes (not when every one is closed or overflowed).
    pub fn try_send(&self, bytes: Bytes) -> bool {
        let attached = self.has_attached.load(Ordering::Relaxed);
        let mut took = false;
        if attached {
            for conn in self.attached.lock().iter() {
                took |= conn.try_send_direct(crate::deliver::filter_tags(&bytes, conn.own_caps()));
            }
        }
        if self.primary_alive.load(Ordering::Relaxed) {
            took |= if attached {
                self.try_send_direct(crate::deliver::filter_tags(&bytes, self.own_caps()))
            } else {
                self.try_send_direct(bytes)
            };
        }
        took
    }

    /// Queue final bytes and request the connection be closed afterwards
    /// (best-effort; dropped if the SendQ is already full).
    pub fn close(&self, bytes: Bytes) {
        let _ = self.mailbox.try_send(Outbound::Close(bytes));
    }

    /// Whether a send has been dropped due to SendQ overflow.
    #[must_use]
    pub fn overflowed(&self) -> bool {
        self.overflow.load(Ordering::Relaxed)
    }

    /// Current display nickname.
    #[must_use]
    pub fn nick(&self) -> String {
        self.data.lock().nick.clone()
    }

    /// `nick!user@host` hostmask (using the displayed, possibly cloaked host).
    #[must_use]
    pub fn hostmask(&self) -> String {
        let d = self.data.lock();
        format!("{}!{}@{}", d.nick, d.user, d.host)
    }

    /// `nick!user@ip` using the real IP — what K-Lines match against.
    #[must_use]
    pub fn real_hostmask(&self) -> String {
        let d = self.data.lock();
        format!("{}!{}@{}", d.nick, d.user, d.real_ip)
    }

    /// The masks server bans are compared with: `nick!user@ip`, and
    /// `nick!user@name` if the host name is known.
    #[must_use]
    pub fn ban_masks(&self) -> Vec<String> {
        let d = self.data.lock();
        std::iter::once(&d.real_ip)
            .chain(&d.real_host)
            .map(|host| format!("{}!{}@{host}", d.nick, d.user))
            .collect()
    }

    /// Whether this client has silenced `source_mask` (`SILENCE`), so a private
    /// message from it must not be delivered.
    #[must_use]
    pub fn silences(&self, source_mask: &str, casemapping: crate::casemap::CaseMapping) -> bool {
        let d = self.data.lock();
        d.silence
            .iter()
            .any(|mask| crate::mask::matches_user(mask, source_mask, casemapping))
    }
}

/// Read-only world view for plugin query host functions (`ferrix.channel_members`,
/// `ferrix.user_info`). Strictly informational: nothing here can mutate state.
/// Render a mode change for the channel history log (`+bo mask nick`).
fn mode_text(flags: &str, args: &[String]) -> String {
    if args.is_empty() {
        flags.to_owned()
    } else {
        format!("{} {}", flags, args.join(" "))
    }
}

impl crate::plugin::WorldView for Server {
    fn bot_is_up(&self, plugin: &str) -> bool {
        self.bots.is_up(plugin)
    }

    fn channel_members(&self, channel: &str) -> Option<Vec<String>> {
        let channel = self.find_channel(&self.fold(channel))?;
        let data = channel.data.lock();
        let mut nicks: Vec<String> = data.members.values().map(|m| m.entry.nick()).collect();
        nicks.extend(data.remote_members.values().map(|m| m.nick.clone()));
        Some(nicks)
    }

    fn user_info_json(&self, nick: &str) -> Option<String> {
        let entry = self.find_client(&self.fold(nick))?;
        let d = entry.data.lock();
        let mut out = String::from("{\"nick\":");
        crate::plugin::push_json_string(&mut out, &d.nick);
        out.push_str(",\"user\":");
        crate::plugin::push_json_string(&mut out, &d.user);
        out.push_str(",\"host\":");
        crate::plugin::push_json_string(&mut out, &d.host);
        out.push_str(",\"account\":");
        match &d.account {
            Some(account) => crate::plugin::push_json_string(&mut out, account),
            None => out.push_str("null"),
        }
        out.push_str(",\"away\":");
        out.push_str(if d.away.is_some() { "true" } else { "false" });
        out.push_str(",\"oper\":");
        out.push_str(if d.oper { "true" } else { "false" });
        out.push_str(",\"bot\":");
        out.push_str(if d.bot { "true" } else { "false" });
        out.push('}');
        Some(out)
    }

    fn server_info_json(&self) -> String {
        let mut out = String::from("{\"name\":");
        crate::plugin::push_json_string(&mut out, &self.info.name);
        out.push_str(",\"sid\":");
        crate::plugin::push_json_string(&mut out, &self.info.sid);
        out.push_str(",\"network\":");
        crate::plugin::push_json_string(&mut out, &self.info.network);
        out.push_str(",\"version\":");
        crate::plugin::push_json_string(&mut out, &self.info.version);
        out.push_str(&format!(
            ",\"users\":{},\"remote_users\":{},\"channels\":{},\"opers\":{},\"servers\":{},\"uptime_secs\":{}}}",
            self.client_count(),
            self.remote_user_count(),
            self.channel_count(),
            self.oper_count(),
            self.remote_server_count(),
            self.uptime_secs(),
        ));
        out
    }

    fn channel_info_json(&self, channel: &str) -> Option<String> {
        let folded = self.fold(channel);
        let entry = self.find_channel(&folded)?;
        let data = entry.data.lock();
        // The key is deliberately hidden: `+k` is a secret, and a plugin that
        // needs to change it can set one rather than read the current value.
        let (flags, _args) = data.modes.render(false);
        let mut out = String::from("{\"name\":");
        crate::plugin::push_json_string(&mut out, &data.name);
        out.push_str(",\"topic\":");
        crate::plugin::push_json_optional(&mut out, data.topic.as_ref().map(|t| t.text.as_str()));
        out.push_str(",\"topic_set_by\":");
        crate::plugin::push_json_optional(&mut out, data.topic.as_ref().map(|t| t.set_by.as_str()));
        out.push_str(",\"modes\":");
        crate::plugin::push_json_string(&mut out, &flags);
        out.push_str(&format!(
            ",\"topic_set_at\":{},\"members\":{},\"remote_members\":{},\"bans\":{},\"created_at\":{},\"registered\":{}}}",
            data.topic.as_ref().map_or(0, |t| t.set_at),
            data.members.len(),
            data.remote_members.len(),
            data.bans.len(),
            data.created_at,
            self.is_channel_registered(&folded),
        ));
        Some(out)
    }

    fn user_channels(&self, nick: &str) -> Option<Vec<String>> {
        let entry = self.find_client(&self.fold(nick))?;
        let folded: Vec<String> = entry.data.lock().channels.iter().cloned().collect();
        Some(
            folded
                .iter()
                .map(|f| {
                    self.find_channel(f)
                        .map_or_else(|| f.clone(), |c| c.data.lock().name.clone())
                })
                .collect(),
        )
    }
}

/// A login as it was made ([`ClientData::login`]).
#[derive(Debug, Clone)]
pub(crate) struct Login {
    pub(crate) account: String,
    /// Which account of that name it is.
    pub(crate) key: Option<crate::account::AccountKey>,
    /// [`Server::config_removals`] when it began.
    pub(crate) began: u64,
}

impl ClientData {
    /// The login to the current account, if any.
    pub(crate) fn login(&self) -> Option<Login> {
        Some(Login {
            account: self.account.clone()?,
            key: self.account_key,
            began: self.login_began,
        })
    }
}

/// Mutable per-client identity and membership.
#[derive(Debug)]
pub struct ClientData {
    /// Display nickname (`*` until the first accepted `NICK`).
    pub nick: String,
    /// Username / ident (without the leading `~`, which is added on display).
    pub user: String,
    /// Displayed hostname (the peer IP, or a cloak once applied).
    pub host: String,
    /// The real source IP (never cloaked), for D-Lines and cloaking.
    pub real_ip: String,
    /// The confirmed host name of `real_ip`, if one was looked up (or a
    /// WEBIRC gateway gave one). Never shown when hosts are cloaked.
    pub real_host: Option<String>,
    /// Real name / GECOS.
    pub realname: String,
    /// Whether registration has completed.
    pub registered: bool,
    /// Folded names of channels this client is in.
    pub channels: HashSet<String>,
    /// Of a plugin's bot that was disconnected: the channels it was in then.
    pub gone_from: Option<HashSet<String>>,
    /// Away message, if the client is away.
    pub away: Option<String>,
    /// Logged-in account name, if authenticated via SASL.
    pub account: Option<String>,
    /// Whether the client is an IRC operator (umode `+o`).
    pub oper: bool,
    /// The `[[operators]]` entry it logged in with, which says what it may
    /// do.
    pub oper_name: Option<String>,
    /// The server notices it asked for (umode `+s`).
    pub topics: crate::oper::Watches,
    /// Whether the connection is TLS-secured (`RPL_WHOISSECURE`).
    pub secure: bool,
    /// The TLS key exchange group (e.g. `X25519MLKEM768`), when known.
    pub tls_kx: Option<String>,
    /// The SHA-256 fingerprint of the client certificate, if it has one.
    pub cert_fingerprint: Option<String>,
    /// Umode `+i`: invisible (excluded from the LUSERS visible count and from
    /// mask-based WHO by non-co-members).
    pub invisible: bool,
    /// Umode `+w`: receives server WALLOPS.
    pub wallops: bool,
    /// Umode `+B` (IRCv3 bot-mode): marks the user as a bot. Reported in WHOIS
    /// (`RPL_WHOISBOT`), WHO flags, and as a bare `@bot` message tag.
    pub bot: bool,
    /// Umode `+R`: takes private messages from people with an account only.
    pub only_accounts: bool,
    /// The bot of a plugin: `+R` does not hold it back.
    pub of_server: bool,
    /// Folded nicks this client is monitoring (MONITOR); mirrored in the
    /// server-wide `monitors` reverse index.
    pub monitor: HashSet<String>,
    /// `draft/metadata-2` key/value pairs on this user.
    pub metadata: HashMap<String, String>,
    /// `draft/metadata-2` keys this client has subscribed to (`METADATA SUB`):
    /// it receives a `METADATA` event whenever any visible user or channel
    /// changes one of them.
    pub metadata_subs: HashSet<String>,
    /// The folded account whose profile keys this connection's metadata
    /// holds (`None`: any profile keys were set as a guest).
    pub profile_account: Option<String>,
    /// Which account of its name this connection is
    /// logged in to: profile changes are mirrored only between sessions of
    /// the same registration, not to a login to an earlier account of the
    /// same name.
    pub account_key: Option<crate::account::AccountKey>,
    /// `account` is one of trusted services on a linked server
    /// (`[[links]] services`): this network knows no more of it than its name.
    pub services_account: bool,
    /// When that login began ([`Server::config_removals`]).
    pub(crate) login_began: u64,
    /// `SILENCE` list: `nick!user@host` globs whose private messages this
    /// client refuses (a personal, server-side ignore).
    pub silence: HashSet<String>,
    /// The DNSBL zone that listed this client's address, for lists with
    /// `action = "mark"` (shown to operators in `WHOIS`).
    pub dnsbl_mark: Option<String>,
    /// Registered as an RFC 2812 service (`SERVICE`) rather than a user: no
    /// channels, hidden from `WHO`, addressed with `SQUERY`.
    pub service: bool,
    /// When the client connected (Unix seconds).
    pub connected_at: u64,
    /// Last time the client sent a command (Unix seconds), for WHOIS idle.
    /// `PING` and `PONG` do not count.
    pub last_active: u64,
    /// `user@host` values this session showed before a host change
    /// (`CHGHOST`, a cloak), newest last, at most [`MAX_FORMER_MASKS`]: its
    /// messages sent under them are still its own (`REDACT`).
    pub former_masks: Vec<String>,
}

/// Most earlier `user@host` values a session remembers.
pub const MAX_FORMER_MASKS: usize = 8;

impl ClientData {
    /// Remember the current `user@host` before the host changes.
    pub fn remember_mask(&mut self) {
        let mask = format!("{}@{}", self.user, self.host);
        // A mask used again moves to the newest end, so the oldest one
        // dropped is the one used least recently.
        self.former_masks.retain(|m| *m != mask);
        if self.former_masks.len() >= MAX_FORMER_MASKS {
            self.former_masks.remove(0);
        }
        self.former_masks.push(mask);
    }

    /// The umodes other servers are told.
    fn shared_umodes(&self) -> Option<String> {
        umode_flags(&[
            (self.oper, 'o'),
            (self.invisible, 'i'),
            (self.bot, crate::command::BOT_UMODE),
            (self.only_accounts, crate::command::ONLY_ACCOUNTS_UMODE),
            (self.of_server, OF_SERVER_UMODE),
        ])
    }
}

impl ClientData {
    fn new(host: String) -> Self {
        Self {
            nick: "*".to_owned(),
            user: String::new(),
            real_ip: host.clone(),
            host,
            realname: String::new(),
            registered: false,
            channels: HashSet::new(),
            gone_from: None,
            away: None,
            account: None,
            oper: false,
            oper_name: None,
            topics: crate::oper::Watches::default(),
            secure: false,
            tls_kx: None,
            cert_fingerprint: None,
            invisible: false,
            wallops: false,
            bot: false,
            only_accounts: false,
            of_server: false,
            monitor: HashSet::new(),
            metadata: HashMap::new(),
            metadata_subs: HashSet::new(),
            profile_account: None,
            account_key: None,
            services_account: false,
            login_began: 0,
            silence: HashSet::new(),
            service: false,
            dnsbl_mark: None,
            real_host: None,
            connected_at: now_unix(),
            last_active: now_unix(),
            former_masks: Vec::new(),
        }
    }
}

/// Held for the duration of a JOIN attempt. While it is alive the channel
/// cannot be reaped (see [`Server::begin_join`]); on drop it releases the
/// in-flight count and reaps the channel if the join was rejected and left it
/// empty. Correct on every exit path (including a panic) via `Drop`.
#[derive(Debug)]
pub struct JoinGuard {
    server: Arc<Server>,
    folded: String,
    channel: Arc<ChannelEntry>,
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        self.channel.joining.fetch_sub(1, Ordering::AcqRel);
        self.server.reap_channel(&self.folded);
    }
}

/// A channel and its membership/topic/modes.
#[derive(Debug)]
pub struct ChannelEntry {
    /// Mutable channel state.
    pub data: Mutex<ChannelData>,
    /// Count of JOINs currently in flight (see [`JoinGuard`]). Incremented while
    /// the `channels` shard lock is held so it cannot race [`Server::reap_channel`],
    /// which refuses to remove a channel while this is non-zero. This closes the
    /// create/reap race where a joiner holds the channel `Arc` but has not yet
    /// inserted its member.
    joining: AtomicU32,
}

impl ChannelEntry {
    fn new(display_name: &str, casemapping: crate::casemap::CaseMapping) -> Self {
        let modes = if crate::casemap::is_modeless_channel(display_name) {
            ChannelModes::modeless()
        } else {
            ChannelModes::default()
        };
        Self {
            data: Mutex::new(ChannelData {
                name: display_name.to_owned(),
                casemapping,
                topic: None,
                members: HashMap::new(),
                remote_members: HashMap::new(),
                modes,
                untouched_defaults: true,
                bans: Vec::new(),
                exceptions: Vec::new(),
                invex: Vec::new(),
                invited: HashMap::new(),
                metadata: HashMap::new(),
                created_at: now_unix(),
                last_knock_ms: 0,
            }),
            joining: AtomicU32::new(0),
        }
    }

    /// Send `bytes` to every member, optionally skipping the client with
    /// `except` id. Holds the channel lock only for the (non-blocking) sends.
    pub fn broadcast(&self, bytes: &Bytes, except: Option<u64>) {
        let data = self.data.lock();
        for member in data.members.values() {
            if Some(member.entry.id) == except {
                continue;
            }
            member.entry.send(bytes.clone());
        }
    }

    /// Snapshot members as `(entry, prefix)` pairs without holding the lock, so
    /// callers can read each client's identity without nesting locks.
    #[must_use]
    pub fn member_snapshot(&self) -> Vec<(Arc<ClientEntry>, MemberPrefix)> {
        self.data
            .lock()
            .members
            .values()
            .map(|m| (m.entry.clone(), m.prefix))
            .collect()
    }

    /// Snapshot remote members (for NAMES/WHO).
    #[must_use]
    pub fn remote_member_snapshot(&self) -> Vec<RemoteMember> {
        self.data.lock().remote_members.values().cloned().collect()
    }
}

/// Mutable channel state.
#[derive(Debug)]
pub struct ChannelData {
    /// Display name (original case of first creator).
    pub name: String,
    /// How the network folds nicks, for the masks of the lists below.
    pub casemapping: crate::casemap::CaseMapping,
    /// Current topic, if set.
    pub topic: Option<Topic>,
    /// Local members, keyed by client id (stable across nick changes).
    pub members: HashMap<u64, Member>,
    /// Members on linked servers, keyed by their network UID.
    pub remote_members: HashMap<String, RemoteMember>,
    /// Channel modes.
    pub modes: ChannelModes,
    /// `+n`/`+t` are still what the channel got when it was created here:
    /// nobody has set or cleared them, and no peer was told of them in a
    /// burst. Such a default gives way to a peer's `-n`/`-t` (a
    /// registration's). Once told in a burst it no longer may: the peer
    /// merges it as a setting, and both sides have to come to the same.
    pub untouched_defaults: bool,
    /// `+b` ban list (hostmask patterns).
    pub bans: Vec<Ban>,
    /// `+e` ban-exception list — a match overrides a `+b` ban.
    pub exceptions: Vec<Ban>,
    /// `+I` invite-exception list — a match bypasses `+i` like a standing invite.
    pub invex: Vec<Ban>,
    /// Folded nicks currently invited, and by whom (see [`Invite`]); consumed
    /// on join.
    pub invited: HashMap<String, Invite>,
    /// `draft/metadata-2` key/value pairs on this channel.
    pub metadata: HashMap<String, String>,
    /// Creation time (Unix seconds).
    pub created_at: u64,
    /// When the last `KNOCK` on this channel was delivered (epoch ms).
    pub last_knock_ms: u64,
}

impl ChannelData {
    /// Is the client with this id a member?
    #[must_use]
    pub fn has_member(&self, id: u64) -> bool {
        self.members.contains_key(&id)
    }

    /// The member record for a client id, if present.
    #[must_use]
    pub fn member(&self, id: u64) -> Option<&Member> {
        self.members.get(&id)
    }

    /// Whether `+l` keeps further users out. Members on linked servers count:
    /// the limit is the channel's, not one server's.
    #[must_use]
    pub fn is_full(&self) -> bool {
        self.modes
            .limit
            .is_some_and(|limit| self.members.len() + self.remote_members.len() >= limit)
    }

    /// Record a pending invitation. An invite flood must not grow the channel's
    /// memory without limit (one that is never accepted stays as long as the
    /// channel does): when full, an arbitrary older one goes. An invitation
    /// from an operator is not weakened by a later one from a member.
    pub fn add_invite(&mut self, folded_nick: String, invite: Invite) {
        if self.invited.len() >= MAX_PENDING_INVITES
            && !self.invited.contains_key(&folded_nick)
            && let Some(victim) = self.invited.keys().next().cloned()
        {
            self.invited.remove(&victim);
        }
        let held = self.invited.entry(folded_nick).or_insert(invite);
        if invite == Invite::ByOperator {
            *held = invite;
        }
    }

    /// Whether a ban or mute that matches the user, and no exception, stops
    /// them from speaking. `+e` with a plain mask lifts both, `+e ~m:<mask>`
    /// only this one. Status (`@`, `+`) is up to the caller.
    #[must_use]
    pub fn is_silenced(&self, hostmask: &str, account: Option<&str>) -> bool {
        let matches = |ban: &Ban| {
            timedban::in_force(&ban.mask).is_some_and(|mask| {
                let mask = mask.strip_prefix(MUTE_PREFIX).unwrap_or(mask);
                ban_matches(mask, hostmask, account, self.casemapping)
            })
        };
        self.bans.iter().any(matches) && !self.exceptions.iter().any(matches)
    }

    /// Whether the user matches any `+b` ban that keeps them out (a mute does
    /// not). Extended masks `~a:<glob>` match on account; all others are
    /// `nick!user@host` globs.
    #[must_use]
    pub fn is_banned(&self, hostmask: &str, account: Option<&str>) -> bool {
        self.bans
            .iter()
            .any(|b| ban_matches(&b.mask, hostmask, account, self.casemapping))
    }

    /// Whether the user matches any `+e` ban exception (overrides a `+b` ban).
    #[must_use]
    pub fn is_excepted(&self, hostmask: &str, account: Option<&str>) -> bool {
        self.exceptions
            .iter()
            .any(|b| ban_matches(&b.mask, hostmask, account, self.casemapping))
    }

    /// Whether the user matches any `+I` invite exception (bypasses `+i`).
    #[must_use]
    pub fn matches_invex(&self, hostmask: &str, account: Option<&str>) -> bool {
        self.invex
            .iter()
            .any(|b| ban_matches(&b.mask, hostmask, account, self.casemapping))
    }
}

/// Accumulates a mode-change string like `+o-v` with correct sign transitions.
#[derive(Default)]
pub(crate) struct ModeAccum {
    pub(crate) flags: String,
    sign: Option<bool>,
    applied: usize,
}

impl ModeAccum {
    pub(crate) fn push(&mut self, adding: bool, c: char) {
        if self.sign != Some(adding) {
            self.flags.push(if adding { '+' } else { '-' });
            self.sign = Some(adding);
        }
        self.flags.push(c);
        self.applied += 1;
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    /// How many mode changes have actually been applied (the `MODES` limit
    /// counts changes, not mode-string characters).
    pub(crate) fn applied_count(&self) -> usize {
        self.applied
    }
}

/// The ban, exception and invitation lists of a channel, for a peer.
fn list_lines(d: &ChannelData, ts: u64) -> Vec<Bytes> {
    list_messages(d, ts)
        .iter()
        .map(LinkMessage::to_line)
        .collect()
}

/// All a peer has to know of a channel besides its members.
fn channel_state(d: &ChannelData) -> Vec<LinkMessage> {
    let mut messages = Vec::new();
    if let Some(topic) = &d.topic {
        messages.push(LinkMessage::Stopic {
            ts: d.created_at,
            channel: d.name.clone(),
            source: "*".to_owned(),
            set_by: topic.set_by.clone(),
            set_at: topic.set_at,
            text: topic.text.clone(),
        });
    }
    let (mut flags, mut args) = d.modes.render(true);
    flags.push_str(&cleared_default_modes(&d.name, &d.modes));
    if d.untouched_defaults {
        args.push(crate::crossing::DEFAULTS.to_owned());
    }
    messages.push(LinkMessage::Smode {
        channel: d.name.clone(),
        source: "*".to_owned(),
        ts: d.created_at,
        flags,
        args,
    });
    messages.extend(list_messages(d, d.created_at));
    messages
}

/// A channel that was dropped because nobody was left in it.
#[derive(Debug)]
struct Reaped {
    folded: String,
    at: Instant,
    created_at: u64,
    state: Vec<LinkMessage>,
    /// Changes that arrived since, in order: made by somebody who had not
    /// heard yet that nobody is left here (see [`Server::note_late_change`]).
    late: Vec<LinkMessage>,
    /// About how many bytes this takes.
    size: usize,
}

impl Reaped {
    fn new(folded: &str, d: &ChannelData) -> Self {
        let state = channel_state(d);
        let lines: usize = state.iter().map(|msg| msg.to_line().len()).sum();
        Self {
            folded: folded.to_owned(),
            at: Instant::now(),
            created_at: d.created_at,
            size: lines + folded.len() + size_of::<Self>() + state.len() * size_of::<LinkMessage>(),
            state,
            late: Vec::new(),
        }
    }
}

/// The channels that were dropped lately, oldest first.
#[derive(Debug, Default)]
struct ReapedChannels {
    channels: VecDeque<Reaped>,
    size: usize,
}

impl ReapedChannels {
    /// Remember one more, and forget the oldest ones if there are too many.
    fn add(&mut self, reaped: Reaped) {
        // The same channel again, which came back in the meantime: a registered
        // one keeps its age.
        self.take(&reaped.folded, reaped.created_at);
        let mut same = self
            .channels
            .iter()
            .filter(|old| old.folded == reaped.folded);
        let oldest = same.next().map(|old| old.created_at);
        if let Some(oldest) = oldest
            && same.count() + 1 >= MAX_REAPED_OF_A_NAME
        {
            self.take(&reaped.folded, oldest);
        }
        self.size += reaped.size;
        self.channels.push_back(reaped);
        while self.channels.len() > MAX_REAPED || self.size > MAX_REAPED_BYTES {
            self.drop_first();
        }
    }

    /// A change of the one of that name created at `created_at`.
    fn add_late(&mut self, folded: &str, created_at: u64, change: LinkMessage) {
        let it = |old: &&mut Reaped| old.created_at == created_at && old.folded == folded;
        if let Some(old) = self.channels.iter_mut().find(it)
            && old.late.len() < MAX_LATE_CHANGES
        {
            let size = change.to_line().len() + size_of::<LinkMessage>();
            old.size += size;
            self.size += size;
            old.late.push(change);
        }
        while self.size > MAX_REAPED_BYTES {
            self.drop_first();
        }
    }

    fn drop_first(&mut self) {
        if let Some(old) = self.channels.pop_front() {
            self.size -= old.size;
        }
    }

    /// When the last one of that name was created.
    fn newest(&self, folded: &str) -> Option<u64> {
        let same = self.channels.iter().filter(|old| old.folded == folded);
        same.map(|old| old.created_at).max()
    }

    /// The one of that name created at `created_at`, which is forgotten.
    fn take(&mut self, folded: &str, created_at: u64) -> Option<Reaped> {
        let it = |old: &Reaped| old.created_at == created_at && old.folded == folded;
        let at = self.channels.iter().position(it)?;
        let old = self.channels.remove(at)?;
        self.size -= old.size;
        Some(old)
    }

    fn forget_old(&mut self) {
        while let Some(old) = self.channels.front()
            && old.at.elapsed() >= REAPED_KEPT
        {
            self.drop_first();
        }
    }
}

/// How long a dropped channel is remembered: a link that is silent for
/// longer is closed.
const REAPED_KEPT: Duration = Duration::from_secs(120);

/// How many dropped channels of one name are remembered.
const MAX_REAPED_OF_A_NAME: usize = 4;

/// How many dropped channels are remembered in all, and how much memory they
/// may take.
const MAX_REAPED: usize = 1024;
const MAX_REAPED_BYTES: usize = 4 * 1024 * 1024;

/// How many changes a dropped channel is remembered with.
const MAX_LATE_CHANGES: usize = 64;

/// [`list_lines`], not encoded.
fn list_messages(d: &ChannelData, ts: u64) -> Vec<LinkMessage> {
    let mut lines = Vec::new();
    for (letter, list) in [('b', &d.bans), ('e', &d.exceptions), ('I', &d.invex)] {
        for chunk in list.chunks(LIST_LINE_ENTRIES) {
            lines.push(LinkMessage::Smode {
                channel: d.name.clone(),
                source: "*".to_owned(),
                ts,
                flags: format!("+{}", letter.to_string().repeat(chunk.len())),
                args: chunk.iter().map(|b| b.mask.clone()).collect(),
            });
        }
    }
    lines
}

/// Entries of a channel list per line to a peer.
const LIST_LINE_ENTRIES: usize = 6;

/// Per-list cap for the `+b`/`+e`/`+I` channel lists (`ISUPPORT MAXLIST`).
pub(crate) const MAX_LIST_ENTRIES: usize = 100;

/// What [`apply_list_mode`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListChange {
    /// The entry was added or removed.
    Applied,
    /// It was there already, or was not there to remove.
    Unchanged,
    /// The list has [`MAX_LIST_ENTRIES`] entries.
    Full,
}

/// Who changes a channel list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListChanger {
    /// A user of this server: the end that they say is the one that counts.
    User,
    /// A server or plugin. Of two ends for a mask the later one stays, on
    /// every server, in whatever order they come.
    Server,
}

/// Apply one add/remove to a channel list mode (`+b`/`+e`/`+I`), enforcing the
/// per-list cap and recording the change for the MODE echo. Shared by all three
/// list modes — and by the local and S2S apply paths — so their semantics
/// cannot drift.
///
/// A mask is in a list once, with an end ([`timedban`]) or without. Adding it
/// with another end replaces it, and records both changes.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_list_mode(
    list: &mut Vec<Ban>,
    adding: bool,
    mask: String,
    set_by: &str,
    accum: &mut ModeAccum,
    applied: &mut Vec<String>,
    flag: char,
    changer: ListChanger,
) -> ListChange {
    // Masks match without regard to case, so they are compared like that.
    let mut found = list.iter().position(|b| b.mask.eq_ignore_ascii_case(&mask));
    if found.is_none() {
        let bare = timedban::mask(&mask);
        let other = list
            .iter()
            .position(|b| timedban::mask(&b.mask).eq_ignore_ascii_case(bare));
        if adding {
            // A peer whose clock is behind may still send what is over.
            if timedban::in_force(&mask).is_none() {
                return ListChange::Unchanged;
            }
            if let Some(at) = other {
                if changer == ListChanger::Server
                    && timedban::end(&list[at].mask) >= timedban::end(&mask)
                {
                    return ListChange::Unchanged;
                }
                accum.push(false, flag);
                applied.push(list.remove(at).mask);
            }
        } else if changer == ListChanger::User {
            // `-b nick` also lifts a ban with an end, and `-b ~t:60:nick`
            // one with any other end, but not one without.
            found = other.filter(|&at| timedban::split(&list[at].mask).is_some());
        }
    }
    match (adding, found) {
        (true, Some(_)) | (false, None) => ListChange::Unchanged,
        (true, None) if list.len() >= MAX_LIST_ENTRIES => ListChange::Full,
        (true, None) => {
            list.push(Ban {
                mask: mask.clone(),
                set_by: set_by.to_owned(),
                set_at: now_unix(),
            });
            accum.push(true, flag);
            applied.push(mask);
            ListChange::Applied
        }
        (false, Some(at)) => {
            // As it was set: servers before 1.16 compare it exactly.
            let removed = list.remove(at);
            accum.push(false, flag);
            applied.push(removed.mask);
            ListChange::Applied
        }
    }
}

/// Read markers kept per account (or, without one, per connected nick).
pub(crate) const MAX_READ_MARKERS: usize = 1000;

/// How far ahead of this server's clock a read marker may lie (ms).
const MARKER_TOLERANCE_MS: u64 = 60_000;

/// Pending invitations kept per channel.
const MAX_PENDING_INVITES: usize = 256;

/// Who issued a pending invitation, which decides what it lifts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Invite {
    /// A member without operator status (possible without `+i` only), or
    /// someone a peer's burst does not name: lifts `+i`.
    ByMember,
    /// A channel operator: lifts `+i` and `+l`.
    ByOperator,
}

impl Invite {
    /// The invitation of a member who is a channel operator, or is not.
    #[must_use]
    pub fn by(operator: bool) -> Self {
        if operator {
            Self::ByOperator
        } else {
            Self::ByMember
        }
    }
}

/// The mute extended ban: `~m:<mask>` in `+b` silences who matches `<mask>`
/// (any other form, `~a:` included) but lets them join; in `+e` it exempts
/// them from being silenced.
pub const MUTE_PREFIX: &str = "~m:";

/// Whether a (normalised) mask may be added to list mode `letter`: a mute
/// needs one mask inside, and means nothing in `+I`.
#[must_use]
pub(crate) fn valid_list_mask(letter: char, mask: &str) -> bool {
    match mask.strip_prefix(MUTE_PREFIX) {
        Some(inner) => letter != 'I' && !inner.is_empty() && !inner.starts_with(MUTE_PREFIX),
        None => true,
    }
}

/// Match a `+b` ban mask against a user (supporting the `~a:` account extban).
/// A mute matches nobody here: see [`ChannelData::is_silenced`]. Nor does an
/// entry that has ended ([`timedban`]), before it is removed, too.
fn ban_matches(
    entry: &str,
    hostmask: &str,
    account: Option<&str>,
    casemapping: crate::casemap::CaseMapping,
) -> bool {
    let Some(mask) = timedban::in_force(entry) else {
        return false;
    };
    if mask.starts_with(MUTE_PREFIX) {
        return false;
    }
    if let Some(pattern) = mask.strip_prefix("~a:") {
        return account.is_some_and(|a| crate::mask::matches(pattern, a));
    }
    crate::mask::matches_user(mask, hostmask, casemapping)
}

/// A channel `+b` ban entry.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Ban {
    /// The hostmask pattern (`nick!user@host` glob).
    pub mask: String,
    /// Who set it.
    pub set_by: String,
    /// When it was set (Unix seconds).
    pub set_at: u64,
}

/// One membership row: the client and its per-channel privileges.
#[derive(Debug)]
pub struct Member {
    /// The member's client handle.
    pub entry: Arc<ClientEntry>,
    /// Op/voice status in this channel.
    pub prefix: MemberPrefix,
}

/// A channel member who lives on a linked (remote) server.
#[derive(Debug, Clone)]
pub struct RemoteMember {
    /// The member's nickname.
    pub nick: String,
    /// The member's username / ident (for `userhost-in-names`, WHO).
    pub user: String,
    /// The member's host (for `userhost-in-names`, WHO).
    pub host: String,
    /// The SID of the server they are on.
    pub server_sid: String,
    /// Op/voice status in this channel.
    pub prefix: MemberPrefix,
}

impl RemoteMember {
    /// `nick!user@host` hostmask.
    #[must_use]
    pub fn hostmask(&self) -> String {
        format!("{}!{}@{}", self.nick, self.user, self.host)
    }
}

/// Per-channel member privileges.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemberPrefix {
    /// Channel operator (`+o`, shown as `@`).
    pub op: bool,
    /// Voiced (`+v`, shown as `+`).
    pub voice: bool,
}

impl MemberPrefix {
    /// The single highest-ranking prefix symbol (`@`, `+`, or empty).
    #[must_use]
    pub fn symbol(self) -> &'static str {
        if self.op {
            "@"
        } else if self.voice {
            "+"
        } else {
            ""
        }
    }

    /// Render prefixes for a NAMES/WHO reply. With `multi_prefix`, all applicable
    /// symbols are shown (e.g. `@+`); otherwise only the highest.
    #[must_use]
    pub fn render(self, multi_prefix: bool) -> String {
        if !multi_prefix {
            return self.symbol().to_owned();
        }
        let mut out = String::new();
        if self.op {
            out.push('@');
        }
        if self.voice {
            out.push('+');
        }
        out
    }
}

/// A channel topic and who set it when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Topic {
    /// The topic text.
    pub text: String,
    /// The nick that set it.
    pub set_by: String,
    /// When it was set (Unix seconds).
    pub set_at: u64,
}

impl Topic {
    /// The order in which a netjoin prefers topics (the greatest wins).
    fn rank(&self) -> (u64, &str, &str) {
        (self.set_at, &self.text, &self.set_by)
    }
}

/// What became of a topic or mode line from a peer's burst.
#[derive(Debug)]
pub enum BurstOutcome {
    /// Applied as it is: pass it on.
    Taken,
    /// Known already: there is nothing to pass on.
    Same,
    /// It conflicted with ours. This is what both came to; every neighbour,
    /// the peer included, needs it instead of the line that arrived.
    Settled(crate::s2s::LinkMessage),
}

/// Flags, arguments as shown and arguments as sent to peers: see
/// `Server::apply_mode_change`.
type AppliedModes = (String, Vec<String>, Vec<String>);

/// The modes are no longer the ones a change was worked out for.
struct ModesChanged;

/// The longest `nick!~user@host` of a user.
const MAX_IDENTITY_LEN: usize =
    crate::casemap::MAX_NICK_LEN + "!~@".len() + 10 + crate::command::MAX_HOST_LEN;

/// The longest name of a server (as for a host).
const MAX_SERVER_NAME_LEN: usize = 63;

/// Bytes for the name of a channel in a line that has to fit. At least as many
/// as an ordinary name can have, so that a channel can get a longer one; other
/// scripts take more bytes for a character.
fn channel_name_bytes(channel: &str) -> usize {
    channel.len().max(crate::casemap::MAX_CHANNEL_LEN)
}

/// Most bytes of mode letters and arguments in one `MODE` line for `channel`:
/// what a line has left after `:<who> MODE <channel>`.
fn mode_line_bytes(channel: &str) -> usize {
    let before = ": MODE ".len() + MAX_IDENTITY_LEN + channel_name_bytes(channel);
    (crate::cap::MAX_LINE - "\r\n".len()).saturating_sub(before)
}

/// The longest entry for a list (`+b`/`+e`/`+I`) of `channel`, with its end if
/// it has one ([`timedban`]). Everybody can read the list then, whoever set it
/// and whatever server they are on. The longest line is that of a list with
/// names: `:<server> 963 <nick> <channel> banex <mask> <set by> <set at>`.
///
/// It is only for what is set here. What another server has in its list has to
/// be in ours, too, and a longer one can always be taken away.
pub(crate) fn max_list_mask_len(channel: &str) -> usize {
    let around = ": 963   banex   0000000000".len()
        + 2 * MAX_SERVER_NAME_LEN
        + crate::casemap::MAX_NICK_LEN
        + channel_name_bytes(channel);
    (crate::cap::MAX_LINE - "\r\n".len()).saturating_sub(around)
}

/// Whether an entry in a list of the channel `d` would get too long (see
/// [`max_list_mask_len`]) if its name were `new_name`. One that is too long
/// already does not count.
pub(crate) fn name_leaves_no_room(d: &ChannelData, new_name: &str) -> bool {
    let (now, then) = (max_list_mask_len(&d.name), max_list_mask_len(new_name));
    [&d.bans, &d.exceptions, &d.invex]
        .into_iter()
        .flatten()
        .any(|entry| (then + 1..=now).contains(&entry.mask.len()))
}

/// Most changes in one `MODE` line: a message has 15 parameters, and the
/// channel and the mode letters take two.
const MODE_LINE_CHANGES: usize = 13;

/// Split a mode change for clients into lines that fit a message. A peer can
/// send whole ban lists at once.
pub(crate) fn mode_lines<'a>(
    channel: &str,
    flags: &str,
    args: &'a [String],
) -> Vec<(String, Vec<&'a String>)> {
    let max = mode_line_bytes(channel);
    let mut lines = Vec::new();
    let (mut line, mut line_args) = (String::new(), Vec::new());
    let (mut bytes, mut changes, mut sign, mut written) = (0, 0, '+', None);
    let mut rest = args.iter();
    for letter in flags.chars() {
        if matches!(letter, '+' | '-') {
            sign = letter;
            continue;
        }
        let takes_arg =
            matches!(letter, 'o' | 'v' | 'b' | 'e' | 'I' | 'k') || (letter == 'l' && sign == '+');
        let arg = if takes_arg { rest.next() } else { None };
        // With names (`draft/named-modes`) it is longer: ` +ban=<mask>`.
        let name = crate::namedmodes::by_letter(true, letter).map_or(1, |m| m.name.len());
        let size = 3 + name + arg.map_or(0, String::len);
        if !line.is_empty() && (bytes + size > max || changes == MODE_LINE_CHANGES) {
            lines.push((std::mem::take(&mut line), std::mem::take(&mut line_args)));
            (bytes, changes, written) = (0, 0, None);
        }
        if written != Some(sign) {
            line.push(sign);
            written = Some(sign);
        }
        line.push(letter);
        line_args.extend(arg);
        bytes += size;
        changes += 1;
    }
    if !line.is_empty() {
        lines.push((line, line_args));
    }
    lines
}

/// `-n`/`-t`, whichever of the modes a new channel starts with are off here.
fn cleared_default_modes(channel: &str, modes: &ChannelModes) -> String {
    let off: String = BOOL_MODES
        .iter()
        .filter(|m| (m.get)(&ChannelModes::default()) && !(m.get)(modes))
        .filter(|m| bool_mode_allowed(channel, m.letter))
        .map(|m| m.letter)
        .collect();
    if off.is_empty() {
        off
    } else {
        format!("-{off}")
    }
}

/// Reduce a burst's modes to what changes a channel that has `ours` already:
/// see [`Server::remote_burst_mode`]. The last value says whether the peer,
/// having had our burst, may have ended up with something else.
fn merge_burst_modes(
    ours: &ChannelModes,
    untouched: bool,
    flags: &str,
    args: &[String],
) -> (String, Vec<String>, bool) {
    let mut out = ModeAccum::default();
    let mut out_args = Vec::new();
    let mut conflict = false;
    let mut rest = args.iter();
    let mut adding = true;
    let defaults = ChannelModes::default();
    for c in flags.chars() {
        match c {
            '+' => adding = true,
            '-' => adding = false,
            'k' if adding => {
                let Some(theirs) = rest.next() else { continue };
                if let Some(ours) = &ours.key {
                    conflict |= ours != theirs;
                    if ours >= theirs {
                        continue;
                    }
                }
                out.push(true, c);
                out_args.push(theirs.clone());
            }
            'l' if adding => {
                let Some(arg) = rest.next() else { continue };
                let Ok(theirs) = arg.parse::<usize>() else {
                    continue;
                };
                if let Some(ours) = ours.limit {
                    conflict |= ours != theirs;
                    if ours >= theirs {
                        continue;
                    }
                }
                out.push(true, c);
                out_args.push(arg.clone());
            }
            'o' | 'v' | 'b' | 'e' | 'I' => {
                if let Some(arg) = rest.next() {
                    out.push(adding, c);
                    out_args.push(arg.clone());
                }
            }
            _ => {
                let mode = BOOL_MODES.iter().find(|m| m.letter == c);
                if let Some(mode) = mode.filter(|m| (m.get)(&defaults)) {
                    // Ours is only what every new channel starts with, theirs
                    // is a choice: a registration restored, say.
                    if !adding && untouched {
                        out.push(false, c);
                        continue;
                    }
                    // One side has a default mode, the other cleared it: the
                    // mode stays, whichever side hears of it first.
                    let differs = (mode.get)(ours) != adding;
                    conflict |= differs;
                    if !adding || !differs {
                        continue;
                    }
                }
                out.push(adding, c);
            }
        }
    }
    (out.flags, out_args, conflict)
}

/// Channel modes. Defaults to `+nt` (no external messages, topic-locked).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelModes {
    /// `+n`: only members may send to the channel.
    pub no_external: bool,
    /// `+t`: only ops may change the topic.
    pub topic_lock: bool,
    /// `+m`: moderated (only voiced/op may speak).
    pub moderated: bool,
    /// `+i`: invite-only.
    pub invite_only: bool,
    /// `+s`: secret (hidden from listings).
    pub secret: bool,
    /// `+p` (RFC 2811): private — hidden from non-members' WHOIS, and its
    /// topic hidden in non-members' LIST.
    pub private: bool,
    /// `+q` (RFC 2811): quiet — members are not told about each other's
    /// JOIN/PART/QUIT/NICK/KICK. Settable by IRC operators only (the RFC
    /// reserves it for servers).
    pub quiet: bool,
    /// `+a` (RFC 2811): anonymous — other members see messages and membership
    /// changes as coming from `anonymous!anonymous@anonymous.`. Only on `&`
    /// (server-local) channels, where nothing leaks over S2S.
    pub anonymous: bool,
    /// `+C`: no CTCP, except `ACTION`.
    pub no_ctcp: bool,
    /// `+c`: no messages with color codes.
    pub no_colors: bool,
    /// `+E`: only end-to-end encrypted messages (see [`crate::e2ee`]).
    pub encrypted: bool,
    /// `+M`: who has no account needs voice or op to speak.
    pub account_to_speak: bool,
    /// `+W`: no link previews.
    pub no_previews: bool,
    /// `+k`: channel key (password).
    pub key: Option<String>,
    /// `+l`: member limit.
    pub limit: Option<usize>,
}

impl Default for ChannelModes {
    fn default() -> Self {
        Self {
            no_external: true,
            topic_lock: true,
            moderated: false,
            invite_only: false,
            secret: false,
            private: false,
            quiet: false,
            anonymous: false,
            no_ctcp: false,
            no_colors: false,
            encrypted: false,
            account_to_speak: false,
            no_previews: false,
            key: None,
            limit: None,
        }
    }
}

impl ChannelModes {
    /// The fixed modes of a modeless (`+`) channel: only `+t` (RFC 2811 §2.2).
    #[must_use]
    pub fn modeless() -> Self {
        Self {
            no_external: false,
            topic_lock: true,
            ..Self::default()
        }
    }
}

/// One simple (no-argument) boolean channel mode. [`BOOL_MODES`] is the single
/// source of truth for these: render, apply, registration seed/build, the
/// `ISUPPORT CHANMODES` type-D group and `RPL_MYINFO` all derive from it, so a
/// new boolean mode is added in exactly one place.
#[derive(Debug)]
pub(crate) struct BoolMode {
    /// Mode letter (e.g. `n`).
    pub letter: char,
    /// Its name for clients with `draft/named-modes`.
    pub name: &'static str,
    /// Read the mode's current state.
    pub get: fn(&ChannelModes) -> bool,
    /// Set the mode's state.
    pub set: fn(&mut ChannelModes, bool),
    /// Persistence bit in a [`RegisteredChannel`] `mode_flags`.
    pub persist_bit: u32,
}

/// Every simple boolean channel mode, in canonical (advertised) order.
pub(crate) const BOOL_MODES: &[BoolMode] = &[
    BoolMode {
        letter: 'C',
        name: "noctcp",
        get: |m| m.no_ctcp,
        set: |m, v| m.no_ctcp = v,
        persist_bit: chanreg::MODE_NO_CTCP,
    },
    BoolMode {
        letter: 'E',
        name: "ferrix.chat/encrypted",
        get: |m| m.encrypted,
        set: |m, v| m.encrypted = v,
        persist_bit: chanreg::MODE_ENCRYPTED,
    },
    BoolMode {
        letter: 'M',
        name: "obsidianirc/regonlyspeak",
        get: |m| m.account_to_speak,
        set: |m, v| m.account_to_speak = v,
        persist_bit: chanreg::MODE_ACCOUNT_TO_SPEAK,
    },
    BoolMode {
        letter: 'W',
        name: "ferrix.chat/nolinkpreviews",
        get: |m| m.no_previews,
        set: |m, v| m.no_previews = v,
        persist_bit: chanreg::MODE_NO_PREVIEWS,
    },
    BoolMode {
        letter: 'a',
        name: "ferrix.chat/anonymous",
        get: |m| m.anonymous,
        set: |m, v| m.anonymous = v,
        persist_bit: chanreg::MODE_ANONYMOUS,
    },
    BoolMode {
        letter: 'c',
        name: "obsidianirc/nocolor",
        get: |m| m.no_colors,
        set: |m, v| m.no_colors = v,
        persist_bit: chanreg::MODE_NO_COLORS,
    },
    BoolMode {
        letter: 'i',
        name: "inviteonly",
        get: |m| m.invite_only,
        set: |m, v| m.invite_only = v,
        persist_bit: chanreg::MODE_INVITE_ONLY,
    },
    BoolMode {
        letter: 'm',
        name: "moderated",
        get: |m| m.moderated,
        set: |m, v| m.moderated = v,
        persist_bit: chanreg::MODE_MODERATED,
    },
    BoolMode {
        letter: 'n',
        name: "noextmsg",
        get: |m| m.no_external,
        set: |m, v| m.no_external = v,
        persist_bit: chanreg::MODE_NO_EXTERNAL,
    },
    BoolMode {
        letter: 'p',
        name: "private",
        get: |m| m.private,
        set: |m, v| m.private = v,
        persist_bit: chanreg::MODE_PRIVATE,
    },
    BoolMode {
        letter: 'q',
        name: "ferrix.chat/quiet",
        get: |m| m.quiet,
        set: |m, v| m.quiet = v,
        persist_bit: chanreg::MODE_QUIET,
    },
    BoolMode {
        letter: 's',
        name: "secret",
        get: |m| m.secret,
        set: |m, v| m.secret = v,
        persist_bit: chanreg::MODE_SECRET,
    },
    BoolMode {
        letter: 't',
        name: "topiclock",
        get: |m| m.topic_lock,
        set: |m, v| m.topic_lock = v,
        persist_bit: chanreg::MODE_TOPIC_LOCK,
    },
];

/// The identity every member of an anonymous (`+a`) channel appears as to the
/// others (RFC 2811 §4.2.1): `anonymous!anonymous@anonymous.`.
pub(crate) const ANONYMOUS: (&str, &str, &str) = ("anonymous", "anonymous", "anonymous.");

/// Whether boolean mode `letter` may be set on the channel named `name`:
/// modeless (`+`) channels accept none, and anonymous (`+a`) is restricted to
/// server-local (`&`) channels (RFC 2811 §4.2.1).
#[must_use]
pub(crate) fn bool_mode_allowed(name: &str, letter: char) -> bool {
    if crate::casemap::is_modeless_channel(name) {
        return false;
    }
    letter != 'a' || crate::casemap::is_local_channel(name)
}

/// The boolean channel-mode letters as a string (e.g. `CEMWacimnpqst`), for the
/// `ISUPPORT CHANMODES` type-D group and `RPL_MYINFO`.
#[must_use]
pub(crate) fn bool_mode_letters() -> String {
    BOOL_MODES.iter().map(|m| m.letter).collect()
}

impl ChannelModes {
    /// Render the mode string and its arguments, e.g. `("+ntl", vec!["50"])`.
    /// If `reveal_key` is false, the key is shown as `*` (used in listings).
    #[must_use]
    pub fn render(&self, reveal_key: bool) -> (String, Vec<String>) {
        let mut flags = String::from("+");
        let mut args = Vec::new();
        for mode in BOOL_MODES {
            if (mode.get)(self) {
                flags.push(mode.letter);
            }
        }
        if let Some(key) = &self.key {
            flags.push('k');
            args.push(if reveal_key {
                key.clone()
            } else {
                "*".to_owned()
            });
        }
        if let Some(limit) = self.limit {
            flags.push('l');
            args.push(limit.to_string());
        }
        (flags, args)
    }
}

/// Look every second for bans of channels whose end has come.
pub fn spawn_ban_timer(server: &Arc<Server>) {
    let server = Arc::downgrade(server);
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            timer.tick().await;
            let Some(server) = server.upgrade() else {
                return;
            };
            server.end_timed_bans();
        }
    });
}

/// Seed a freshly-created channel with a registration's saved topic and modes.
fn seed_from_registration(channel: &ChannelEntry, record: &RegisteredChannel) {
    let mut d = channel.data.lock();
    if let Some(text) = &record.topic_text {
        d.topic = Some(Topic {
            text: text.clone(),
            set_by: record.topic_setby.clone(),
            set_at: record.topic_setat,
        });
    }
    let f = record.mode_flags;
    for mode in BOOL_MODES {
        (mode.set)(&mut d.modes, f & mode.persist_bit != 0);
    }
    d.modes.key = record.key.clone();
    d.modes.limit = record.limit.map(|v| v as usize);
    // What ended while nobody was here is over.
    let lasting = |list: &[Ban]| -> Vec<Ban> {
        let lasts = |ban: &&Ban| timedban::in_force(&ban.mask).is_some();
        list.iter().filter(lasts).cloned().collect()
    };
    d.bans = lasting(&record.lists.bans);
    d.exceptions = lasting(&record.lists.exceptions);
    d.invex = lasting(&record.lists.invex);
    // The channel is the one that was registered, not a new one: its age
    // decides which side's modes win when servers link.
    if record.created_at > 0 {
        d.created_at = record.created_at;
    }
    d.untouched_defaults = false;
}

/// Build a registration record from a channel's current topic and modes.
fn build_registration(folded: &str, founder: &str, channel: &ChannelEntry) -> RegisteredChannel {
    let d = channel.data.lock();
    let mut flags = 0u32;
    for mode in BOOL_MODES {
        if (mode.get)(&d.modes) {
            flags |= mode.persist_bit;
        }
    }
    let (topic_text, topic_setby, topic_setat) = match &d.topic {
        Some(t) => (Some(t.text.clone()), t.set_by.clone(), t.set_at),
        None => (None, String::new(), 0),
    };
    RegisteredChannel {
        folded: folded.to_owned(),
        name: d.name.clone(),
        founder: founder.to_owned(),
        topic_text,
        topic_setby,
        topic_setat,
        mode_flags: flags,
        key: d.modes.key.clone(),
        limit: d.modes.limit.map(|v| v as u64),
        created_at: d.created_at,
        lists: chanreg::ChannelLists {
            bans: d.bans.clone(),
            exceptions: d.exceptions.clone(),
            invex: d.invex.clone(),
        },
        access: Vec::new(),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_secret::pw;

    fn test_server() -> Arc<Server> {
        Server::new(ServerInfo {
            name: "irc.a".to_owned(),
            sid: "1AA".to_owned(),
            network: "n".to_owned(),
            description: "test server".into(),
            icon: None,
            version: "v".to_owned(),
            created: "c".to_owned(),
            casemapping: crate::casemap::CaseMapping::Ascii,
            chantypes: "#&+".to_owned(),
            motd: Vec::new(),
            history_len: 10,
            history_max_targets: 1000,
            max_channels: 50,
            cloak_key: None,
            sts: None,
        })
    }

    #[test]
    fn a_kept_message_of_a_peer_counts_once_and_only_if_it_is_encrypted() {
        let server = test_server();
        server
            .accounts
            .register("bob", pw("a-password"), None, None)
            .unwrap();
        let sealed = format!("1:AAEAAh{}", "A".repeat(60));
        let take = |msgid: &str, target: &str, account: Option<&str>, sealed: &str| {
            let message = crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: msgid.to_owned(),
                time_ms: 1,
                source: "alice!a@h".to_owned(),
                account: account.map(str::to_owned),
                kind: crate::history::MessageKind::PrivMsg,
                target: target.to_owned(),
                text: crate::e2ee::stored_text("", Some(sealed)),
            };
            server.keep_remote_sealed("2BB", message, sealed, &Bytes::new())
        };
        let kept = |target: &str| {
            let key = crate::history::pair_key("a:alice", &format!("a:{target}"));
            server
                .history
                .latest(&key, &crate::history::Selector::Latest, 10, true)
                .len()
        };
        assert!(take("m1", "Bob", Some("Alice"), &sealed));
        assert!(!take("m1", "bob", Some("alice"), &sealed), "again");
        assert!(!take("m2", "bob", Some("alice"), "1:cGxhaW4gdGV4dA"));
        assert!(!take("m3", "bob", None, &sealed), "from nobody");
        assert_eq!(kept("bob"), 1);
        // Not known here, but maybe further on.
        assert!(take("m4", "carol", Some("alice"), &sealed));
        assert_eq!(kept("carol"), 0);
    }

    fn kept_message(msgid: &str, sealed: &str) -> crate::history::StoredMessage {
        crate::history::StoredMessage {
            withheld_from: None,
            tags: None,
            bot: false,
            msgid: msgid.to_owned(),
            time_ms: 1,
            source: "alice!a@h".to_owned(),
            account: Some("alice".to_owned()),
            kind: crate::history::MessageKind::PrivMsg,
            target: "bob".to_owned(),
            text: crate::e2ee::stored_text("", Some(sealed)),
        }
    }

    #[test]
    fn a_kept_message_is_stored_and_passed_on_as_one_step_for_a_redaction() {
        let server = test_server();
        server
            .accounts
            .register("bob", pw("a-password"), None, None)
            .unwrap();
        let (link, mut rx) = link_handle("3CC", "irc.c");
        server.register_link(link);
        let key = server.kept_key("alice", "bob");
        let sealed = format!("1:AAEAAh{}", "A".repeat(60));
        for own in [true, false] {
            let id = format!("m{own}");
            // A redaction (or anything else in this conversation) is at work.
            let order = server.history_order(&key);
            let keeping = {
                let (server, sealed) = (server.clone(), sealed.clone());
                let message = kept_message(&id, &sealed);
                std::thread::spawn(move || {
                    let line = Bytes::from_static(b"the line\r\n");
                    if own {
                        server.keep_sealed_everywhere(message, &sealed, &line);
                    } else {
                        server.keep_remote_sealed("2BB", message, &sealed, &line);
                    }
                })
            };
            std::thread::sleep(std::time::Duration::from_millis(100));
            assert!(server.history.find(&key, &id).is_none(), "{id}");
            assert!(rx.try_recv().is_err(), "{id}");
            drop(order);
            keeping.join().unwrap();
            assert!(server.history.find(&key, &id).is_some(), "{id}");
            assert_eq!(&*rx.try_recv().unwrap(), b"the line\r\n", "{id}");
        }
    }

    #[test]
    fn a_kept_message_reaches_whoever_has_logged_in_since() {
        let server = test_server();
        server
            .accounts
            .register("bob", pw("a-password"), None, None)
            .unwrap();
        let (robert, mut rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        {
            let mut d = robert.data.lock();
            d.nick = "robert".to_owned();
            d.registered = true;
            d.account = Some("Bob".to_owned());
        }
        let mut caps = CapSet::empty();
        caps.insert(crate::cap::Cap::MessageTags);
        robert.set_caps(caps);
        server.claim_nick("robert", &robert);
        let sealed = format!("1:AAEAAh{}", "A".repeat(60));
        let line = Bytes::new();
        server.keep_remote_sealed("2BB", kept_message("m1", &sealed), &sealed, &line);
        // Another link brings it as well: once is enough.
        server.keep_remote_sealed("3CC", kept_message("m1", &sealed), &sealed, &line);
        server.keep_sealed_everywhere(kept_message("m2", &sealed), &sealed, &line);
        let got = drain_mailbox(&mut rx);
        for id in ["m1", "m2"] {
            assert_eq!(got.matches(&format!("msgid={id}")).count(), 1, "{got}");
        }
        assert_eq!(got.matches(&sealed).count(), 2, "{got}");
        assert!(got.contains(":alice!a@h PRIVMSG robert :"), "{got}");
        // From somebody who is ignored: neither now nor later.
        robert.data.lock().silence.insert("alice!*@*".to_owned());
        server.keep_remote_sealed("2BB", kept_message("m3", &sealed), &sealed, &line);
        assert!(!drain_mailbox(&mut rx).contains(&sealed));
        let stored = server.history.find(&server.kept_key("alice", "bob"), "m3");
        assert_eq!(stored.unwrap().withheld_from.as_deref(), Some("a:bob"));
    }

    #[test]
    fn a_kept_message_reaches_every_user_of_the_account() {
        let server = test_server();
        server
            .accounts
            .register("bob", pw("a-password"), None, None)
            .unwrap();
        let login = |id: u64, nick: &str, account: &str| {
            let (user, rx) = ClientEntry::new(id, "127.0.0.1".to_owned(), 64);
            {
                let mut d = user.data.lock();
                d.nick = nick.to_owned();
                d.registered = true;
                d.account = Some(account.to_owned());
            }
            let mut caps = CapSet::empty();
            caps.insert(crate::cap::Cap::MessageTags);
            user.set_caps(caps);
            server.claim_nick(nick, &user);
            (user, rx)
        };
        let (phone, mut phone_rx) = login(1, "bob-phone", "bob");
        let (desk, mut desk_rx) = login(2, "bob-desk", "Bob");
        let (_carol, mut carol_rx) = login(3, "carol", "carol");
        let sealed = format!("1:AAEAAh{}", "A".repeat(60));
        let keep = |id: &str| {
            server.keep_remote_sealed("2BB", kept_message(id, &sealed), &sealed, &Bytes::new());
            let stored = server.history.find(&server.kept_key("alice", "bob"), id);
            stored.unwrap().withheld_from.clone()
        };
        assert_eq!(keep("m1"), None);
        for (rx, nick) in [(&mut phone_rx, "bob-phone"), (&mut desk_rx, "bob-desk")] {
            let got = drain_mailbox(rx);
            assert_eq!(got.matches("msgid=m1").count(), 1, "{nick}: {got}");
            assert!(got.contains(&format!("PRIVMSG {nick} :")), "{got}");
        }
        // One of them ignores the sender: the other one still gets it, also
        // from the history.
        phone.data.lock().silence.insert("alice!*@*".to_owned());
        assert_eq!(keep("m2"), None);
        assert!(!drain_mailbox(&mut phone_rx).contains("msgid=m2"));
        assert!(drain_mailbox(&mut desk_rx).contains("msgid=m2"));
        // Both do.
        desk.data.lock().silence.insert("alice!*@*".to_owned());
        assert_eq!(keep("m3").as_deref(), Some("a:bob"));
        for rx in [&mut phone_rx, &mut desk_rx, &mut carol_rx] {
            assert!(!drain_mailbox(rx).contains(&sealed));
        }
    }

    #[test]
    fn an_acknowledged_handshake_stays_deleted_in_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let (store, records) =
            ChanRegStore::open(&dir.path().join("chanreg.sqlite3").display().to_string()).unwrap();
        let server = test_server();
        server.attach_chanreg(store, records).unwrap();
        let phone = ("bob".to_owned(), "phone".to_owned());
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                // The other side fetches as fast as it can.
                while !done.load(std::sync::atomic::Ordering::Relaxed)
                    || !server.mailbox.waiting(&phone, 1).0.is_empty()
                {
                    let (mail, _) = server.mailbox.waiting(&phone, usize::MAX);
                    let ids: Vec<&str> = mail.iter().map(|m| m.id.as_str()).collect();
                    server.acknowledge_key_mail(&phone, &ids);
                }
            });
            for _ in 0..200 {
                server.send_key_mail("alice", "AAAA", vec![phone.clone()]);
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        });
        let left = server.chanreg.get().unwrap().load_key_mail();
        assert!(left.is_empty(), "{} came back", left.len());
    }

    fn remote(sid: &str, uid: &str, nick: &str) -> RemoteUser {
        RemoteUser {
            server_sid: sid.to_owned(),
            uid: uid.to_owned(),
            nick: nick.to_owned(),
            user: "u".to_owned(),
            host: "h".to_owned(),
            account: None,
            realname: "r".to_owned(),
            away: None,
            oper: false,
            invisible: false,
            bot: false,
            only_accounts: false,
            of_server: false,
            epoch: String::new(),
        }
    }

    /// A server holding `#general` with one remote member, ready for the
    /// plugin-action tests below.
    fn server_with_remote_channel() -> (Arc<Server>, Arc<ChannelEntry>) {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBaaa", "bob"))
                .is_none()
        );
        server.remote_join("#general", "2BBaaa", MemberPrefix::default(), 0);
        let channel = server.find_channel("#general").expect("channel exists");
        (server, channel)
    }

    /// An operator's `MODE +n` on a new channel changes no mode, but makes a
    /// setting of the default: a merge worked out before it must not apply.
    #[test]
    fn a_merge_starts_again_when_a_default_becomes_a_setting() {
        let (server, channel) = server_with_remote_channel();
        let before = channel.data.lock().modes.clone();
        server.remote_mode("#general", "2BBaaa", 0, "+n", &[]);
        assert!(channel.data.lock().modes == before);
        let stale = server.apply_modes_to("#general", "*", 0, "-n", &[], Some((&before, true)));
        assert!(stale.is_err());
        assert!(channel.data.lock().modes.no_external);
    }

    /// Whatever order the ends of a mask come in from other servers, the later
    /// one stays, and what is over does not come back.
    #[test]
    fn peers_settle_on_the_later_end() {
        let at = |secs| timedban::with_end(now_unix() + secs, "x!*@*");
        let ends = [at(60), at(120), "X!*@*".to_owned()];
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let (server, channel) = server_with_remote_channel();
            for (seen, at) in order.into_iter().enumerate() {
                server.remote_mode("#general", "2BBaaa", 0, "+b", &[ends[at].clone()]);
                let latest = *order[..=seen].iter().max().unwrap();
                let d = channel.data.lock();
                let bans: Vec<&str> = d.bans.iter().map(|b| b.mask.as_str()).collect();
                assert_eq!(bans, [ends[latest].as_str()], "{order:?}");
            }
        }
        let (server, channel) = server_with_remote_channel();
        let over = timedban::with_end(now_unix() - 1, "x!*@*");
        // (As a server that has it still sends it.)
        server.remote_mode("#general", "2BBaaa", 0, "+b", std::slice::from_ref(&over));
        assert!(channel.data.lock().bans.is_empty());
        // From a server that is behind, or too old to know what it is.
        let without = |flags: &str, args: &[String]| {
            let args = args.to_vec();
            server.without_ended("#general", flags, &args)
        };
        let nothing = Some((String::new(), Vec::new()));
        assert_eq!(without("-b", std::slice::from_ref(&over)), nothing);
        channel.data.lock().bans.push(Ban {
            mask: over.clone(),
            set_by: "x".to_owned(),
            set_at: 0,
        });
        assert_eq!(without("-b", std::slice::from_ref(&over)), None);
        // (It is a ban, not an exception.)
        assert_eq!(without("-e", std::slice::from_ref(&over)), nothing);
        server.remote_mode("#general", "2BBaaa", 0, "-b", std::slice::from_ref(&over));
        assert!(channel.data.lock().bans.is_empty());
        // Only that is left out. The rest is passed on, with its arguments.
        let [y, k] = ["y!*@*", "k"].map(str::to_owned);
        let mixed = |masks: [&String; 4]| masks.map(String::clone);
        assert_eq!(
            without("-bmb+k-b", &mixed([&over, &y, &k, &over])),
            Some(("-mb+k".to_owned(), vec![y.clone(), k.clone()]))
        );
        assert_eq!(
            without("-klob+l", &mixed([&k, &over, &k, &y])[..3]),
            Some(("-klo+l".to_owned(), vec![k.clone(), k.clone()]))
        );
        // What the same change has added is here by then.
        assert_eq!(without("+b-b", &[over.clone(), over.clone()]), None);
        assert_eq!(
            without("+e-b", &[over.clone(), over.clone()]),
            Some(("+e".to_owned(), vec![over.clone()]))
        );
        for (flags, args) in [
            ("-b", &[y][..]),
            ("+b", std::slice::from_ref(&over)),
            ("-m", &[]),
            ("", &[]),
        ] {
            assert_eq!(without(flags, args), None, "{flags}");
        }
        assert_eq!(server.without_ended("#other", "-b", &[over]), None);
    }

    /// A change of ours that replaces an entry names both to the peers.
    #[test]
    fn peers_are_told_which_entry_a_later_end_replaces() {
        let (server, _channel) = server_with_remote_channel();
        let (tx, mut rx) = mpsc::channel::<Bytes>(256);
        let link = LinkHandle::new("3CC".into(), "irc.c".into(), "C".into(), tx);
        server.try_register_link(link).unwrap();
        while rx.try_recv().is_ok() {}
        let [first, later] = [60, 120].map(|secs| timedban::with_end(now_unix() + secs, "x!*@*"));
        server.server_mode("#general", "+b", std::slice::from_ref(&first));
        server.server_mode("#general", "+bm", std::slice::from_ref(&later));
        server.server_mode("#general", "+b", std::slice::from_ref(&first));
        let mut told = Vec::new();
        while let Ok(line) = rx.try_recv() {
            let line = String::from_utf8_lossy(&line).trim_end().replace(" :", " ");
            // (Not the `PING` of the link.)
            if line.starts_with("SMODE ") {
                told.push(line.split(' ').skip(4).collect::<Vec<_>>().join(" "));
            }
        }
        assert_eq!(
            told,
            [format!("+b {first}"), format!("-b+bm {first} {later}")]
        );
    }

    /// The `+nt` a new channel starts with gives way to a peer's `-nt`, until
    /// it has gone out in a burst: then the peer takes it for a setting.
    #[test]
    fn default_modes_give_way_until_they_are_burst() {
        for burst in [false, true] {
            let (server, channel) = server_with_remote_channel();
            let (alice, _lines) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
            let alice = Member {
                entry: alice,
                prefix: MemberPrefix::default(),
            };
            channel.data.lock().members.insert(1, alice);
            if burst {
                let (tx, _rx) = mpsc::channel::<Bytes>(256);
                let link = LinkHandle::new("3CC".into(), "irc.c".into(), "C".into(), tx);
                server.try_register_link(link).unwrap();
                assert!(!server.burst_lines("3CC").is_empty());
            }
            server.remote_burst_mode("2BB", "#general", 0, "+s-nt", &[]);
            let modes = channel.data.lock().modes.clone();
            assert!(modes.secret);
            assert_eq!((modes.no_external, modes.topic_lock), (burst, burst));
        }
    }

    /// A peer can send a whole ban list in one frame. Clients get it in lines
    /// of at most 15 parameters, when it is set and when a conflict clears it.
    #[test]
    fn long_mode_changes_from_a_peer_fit_client_messages() {
        let (server, channel) = server_with_remote_channel();
        let (alice, mut lines) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        channel.data.lock().members.insert(
            alice.id,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );
        let masks: Vec<String> = (0..30).map(|i| format!("*!*@h{i}")).collect();
        server.remote_mode("#general", "*", 0, &format!("+{}", "b".repeat(30)), &masks);
        let mut check = |sign: &str| {
            let mut got = Vec::new();
            while let Ok(Outbound::Line(line)) = lines.try_recv() {
                let line = String::from_utf8_lossy(&line).trim_end().to_owned();
                let params: Vec<&str> = line.split(' ').skip(2).collect();
                assert!(params.len() <= 15, "{} parameters: {line}", params.len());
                assert!(params[1].starts_with(sign), "{line}");
                assert_eq!(params[1].matches('b').count(), params.len() - 2);
                got.extend(params[2..].iter().map(|m| (*m).to_owned()));
            }
            got.sort();
            let mut wanted = masks.clone();
            wanted.sort();
            assert_eq!(got, wanted);
        };
        check("+");
        server.reconcile_channel_ts(&channel, 1);
        check("-");
    }

    /// Each line can be said as `PROP`, too, within 15 parameters.
    #[test]
    fn mode_lines_have_room_for_names() {
        let masks: Vec<String> = (0..40).map(|i| format!("*!*@{i}.example")).collect();
        let lines = mode_lines("#c", &format!("-Caimnpqst{}", "b".repeat(40)), &masks);
        assert!(lines.len() > 3);
        let mut seen = 0;
        for (flags, args) in &lines {
            let mut body = format!(":irc.example MODE #c {flags}");
            for arg in args {
                body.push(' ');
                body.push_str(arg);
            }
            let prop = crate::namedmodes::from_mode(&body).unwrap();
            assert!(prop.len() < 500, "{prop}");
            seen += prop.matches("-ban=").count();
        }
        assert_eq!(seen, 40);
    }

    #[test]
    fn mode_lines_keep_signs_and_arguments_together() {
        let args: Vec<String> = ["key", "7", "bob"].map(str::to_owned).to_vec();
        let lines = mode_lines("#c", "+nkl-tl+o", &args);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].0, "+nkl-tl+o");
        assert_eq!(lines[0].1, args.iter().collect::<Vec<_>>());
    }

    /// A live key change while a burst with a lesser key arrives: the burst
    /// is merged with the key as it is by then, not as it was.
    #[test]
    fn a_burst_mode_never_undoes_a_live_change() {
        let (server, channel) = server_with_remote_channel();
        let (alice, _lines) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        channel.data.lock().members.insert(
            alice.id,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );
        for round in 0..3000 {
            channel.data.lock().modes.key = Some("a".to_owned());
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    server.remote_burst_mode("2BB", "#general", 0, "+k", &["m".to_owned()]);
                });
                scope.spawn(|| {
                    start.wait();
                    server.remote_mode("#general", "2BBaaa", 0, "+k", &["z".to_owned()]);
                });
            });
            let key = channel.data.lock().modes.key.clone();
            assert_eq!(key.as_deref(), Some("z"), "round {round}");
        }
    }

    /// TS6 peers skip a server's topic that is not newer than theirs.
    #[test]
    fn a_plugin_topic_is_newer_than_the_one_it_replaces() {
        let (server, channel) = server_with_remote_channel();
        let ahead = now_unix() + 30;
        server.remote_topic("#general", "2BBaaa", "bob", ahead, "first");
        server.plugin_topic("#general", "second");
        let topic = channel.data.lock().topic.clone().unwrap();
        assert_eq!((topic.text.as_str(), topic.set_at), ("second", ahead + 1));
    }

    /// A newer topic set while an older one arrives in a burst must win,
    /// whichever comes first.
    #[test]
    fn a_burst_topic_never_replaces_a_newer_one() {
        let (server, channel) = server_with_remote_channel();
        for round in 0..3000 {
            channel.data.lock().topic = None;
            let start = std::sync::Barrier::new(2);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    start.wait();
                    server.remote_burst_topic("2BB", "#general", "bob", 5, "old");
                });
                scope.spawn(|| {
                    start.wait();
                    server.remote_topic("#general", "2BBaaa", "bob", 9, "new");
                });
            });
            let topic = channel.data.lock().topic.clone().unwrap();
            assert_eq!(topic.text, "new", "round {round}");
        }
    }

    #[test]
    fn plugin_mode_and_topic_actions_apply_as_the_server() {
        use crate::plugin::Action;
        let (server, channel) = server_with_remote_channel();

        server.apply_plugin_actions(vec![
            Action::Mode {
                channel: "#general".to_owned(),
                flags: "+m".to_owned(),
                args: Vec::new(),
            },
            Action::Topic {
                channel: "#general".to_owned(),
                text: "quiet please".to_owned(),
            },
        ]);

        let data = channel.data.lock();
        assert!(data.modes.moderated);
        let topic = data.topic.as_ref().expect("topic set");
        assert_eq!(topic.text, "quiet please");
        // The server signs its own moderation, not some user's nick.
        assert_eq!(topic.set_by, "irc.a");
    }

    #[test]
    fn plugin_kick_action_removes_a_remote_member() {
        use crate::plugin::Action;
        let (server, channel) = server_with_remote_channel();
        assert_eq!(channel.data.lock().remote_members.len(), 1);

        server.apply_plugin_actions(vec![Action::Kick {
            channel: "#general".to_owned(),
            nick: "bob".to_owned(),
            reason: "spam".to_owned(),
        }]);

        assert!(channel.data.lock().remote_members.is_empty());
    }

    #[test]
    fn plugin_mode_action_refuses_an_unresolvable_target() {
        use crate::plugin::Action;
        let (server, channel) = server_with_remote_channel();

        // `+o ghost` names nobody: the whole change is dropped rather than
        // applying the half of it that happens to resolve.
        server.apply_plugin_actions(vec![Action::Mode {
            channel: "#general".to_owned(),
            flags: "+mo".to_owned(),
            args: vec!["ghost".to_owned()],
        }]);

        assert!(!channel.data.lock().modes.moderated);
    }

    #[test]
    fn plugin_message_to_a_remote_user_travels_by_nick() {
        use crate::plugin::Action;
        let server = test_server();
        let (tx, mut rx) = mpsc::channel(8);
        server.register_link(LinkHandle::new(
            "2BB".to_owned(),
            "irc.b".to_owned(),
            "peer".to_owned(),
            tx,
        ));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBaaa", "bob"))
                .is_none()
        );
        while rx.try_recv().is_ok() {} // drop the introduction burst

        server.apply_plugin_actions(vec![Action::Message {
            target: "bob".to_owned(),
            text: "hello".to_owned(),
        }]);

        let frame = rx.try_recv().expect("the message is routed to the peer");
        let frame = String::from_utf8_lossy(&frame).into_owned();
        // The receiving server resolves the target as a nickname, so a UID here
        // would be dropped on arrival.
        assert!(frame.contains(" bob "), "target must be a nick: {frame}");
        assert!(!frame.contains("2BBaaa"), "UID leaked to the wire: {frame}");
        assert!(frame.contains("hello"));
    }

    #[test]
    fn applied_mode_arguments_stay_aligned_with_applied_flags() {
        let (server, channel) = server_with_remote_channel();
        // Pre-existing ban: adding it again applies nothing.
        channel.data.lock().bans.push(Ban {
            mask: "*!*@dup.example".to_owned(),
            set_by: "someone".to_owned(),
            set_at: 0,
        });

        // `+bo <dup> <bob>`: the ban is a no-op, the op is not. Everything the
        // caller propagates has to describe the op alone — otherwise the peer
        // consumes the ban mask as the `+o` target.
        let (flags, applied, wire) = server
            .apply_mode_change(
                "#general",
                "*",
                0,
                "+bo",
                &["*!*@dup.example".to_owned(), "2BBaaa".to_owned()],
            )
            .expect("the op applies");
        assert_eq!(flags, "+o");
        assert_eq!(applied, vec!["bob".to_owned()]);
        assert_eq!(wire, vec!["2BBaaa".to_owned()]);
        assert!(channel.data.lock().remote_members["2BBaaa"].prefix.op);
    }

    #[test]
    fn a_nick_colliding_with_a_server_name_is_still_judged_as_a_user() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_server(
                    "2BB",
                    RemoteServer {
                        sid: "3CC".to_owned(),
                        name: "services".to_owned(),
                        uplink: "2BB".to_owned(),
                        description: "d".to_owned(),
                    }
                )
                .is_ok()
        );
        // A user whose nick happens to equal that dotless server name. Nothing
        // forbids either name, so the two must be told apart by shape: a user
        // source always carries the full mask, a server source never does.
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCaaa", "services"))
                .is_none()
        );

        // The user, judged as a user — not shadowed by the server of that name.
        assert!(server.remote_source_authorized("2BB", "services!u@h"));
        assert!(!server.remote_source_authorized("9ZZ", "services!u@h"));
        // The server, judged as a server.
        assert!(server.remote_source_authorized("2BB", "services"));
        assert!(!server.remote_source_authorized("9ZZ", "services"));
    }

    #[test]
    fn propagated_plugin_actions_name_the_originating_server() {
        use crate::plugin::Action;
        let (server, _channel) = server_with_remote_channel();
        let (tx, mut rx) = mpsc::channel(32);
        server.register_link(LinkHandle::new(
            "9ZZ".to_owned(),
            "irc.z".to_owned(),
            "peer".to_owned(),
            tx,
        ));

        server.apply_plugin_actions(vec![
            Action::Mode {
                channel: "#general".to_owned(),
                flags: "+m".to_owned(),
                args: Vec::new(),
            },
            Action::Topic {
                channel: "#general".to_owned(),
                text: "quiet".to_owned(),
            },
        ]);

        let mut frames = Vec::new();
        while let Ok(frame) = rx.try_recv() {
            frames.push(String::from_utf8_lossy(&frame).into_owned());
        }
        let smode = frames
            .iter()
            .find(|f| f.contains("SMODE"))
            .expect("the mode change is propagated");
        let stopic = frames
            .iter()
            .find(|f| f.contains("STOPIC"))
            .expect("the topic change is propagated");
        // A `*` source would make the peer attribute the change to *itself* and
        // treat it as a burst, which is excluded from channel history.
        for frame in [smode, stopic] {
            assert!(frame.contains("irc.a"), "not attributed: {frame}");
            assert!(!frame.contains(" * "), "bursts as `*`: {frame}");
        }
    }

    #[test]
    fn guest_dm_identity_is_not_reused_after_a_restart() {
        // Client ids restart at 1 with the process: a guest of the next run
        // with the same id must not land in a persisted conversation of a
        // guest of this run.
        let guest = |server: &Server| {
            let (entry, _rx) = ClientEntry::new(1, "h".to_owned(), 16);
            {
                let mut d = entry.data.lock();
                d.nick = "bob".to_owned();
                d.registered = true;
            }
            assert!(server.claim_nick("bob", &entry));
            (server.dm_identity("bob"), entry)
        };
        let before = test_server();
        let (old_identity, _old) = guest(&before);
        let after = test_server();
        let (new_identity, _new) = guest(&after);
        assert!(old_identity.starts_with("g:") && new_identity.starts_with("g:"));
        assert_ne!(old_identity, new_identity, "same UID, different run");
        // The display of a party still resolves this run's guest, and only
        // shows the bare UID for an earlier run's.
        assert_eq!(after.dm_party_display(&new_identity), "bob");
        assert_ne!(after.dm_party_display(&old_identity), "bob");
    }

    #[test]
    fn remote_guest_dm_identity_is_not_reused_for_the_next_holder_of_a_uid() {
        // A remote server's uids restart with it: the next guest there with
        // the same uid must not land in a conversation of the previous one.
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBAAAAAB", "bob"))
                .is_none()
        );
        let first = server.dm_identity("bob");
        assert!(first.starts_with("g:2BBAAAAAB."));
        assert_eq!(server.dm_party_display(&first), "bob");
        // A re-introduction (burst refresh) keeps the identity.
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBAAAAAB", "bob"))
                .is_none()
        );
        assert_eq!(server.dm_identity("bob"), first);

        server.remote_quit("2BBAAAAAB", "restart");
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBAAAAAB", "mallory"))
                .is_none()
        );
        let second = server.dm_identity("mallory");
        assert_ne!(first, second, "same uid, different user");
        assert_eq!(server.dm_party_display(&second), "mallory");
        assert_ne!(server.dm_party_display(&first), "mallory");
    }

    #[test]
    fn plugin_message_to_a_local_user_is_tagged_and_recorded() {
        use crate::plugin::Action;
        let server = test_server();
        let (entry, _rx) = ClientEntry::new(1, "h".to_owned(), 16);
        {
            let mut d = entry.data.lock();
            d.nick = "alice".to_owned();
            d.registered = true;
        }
        assert!(server.claim_nick("alice", &entry));

        server.apply_plugin_actions(vec![Action::Message {
            target: "alice".to_owned(),
            text: "hello".to_owned(),
        }]);

        // Filed under the guest's session identity, not its reusable nick.
        let key = crate::history::pair_key(&server.fold("irc.a"), &server.dm_identity("alice"));
        assert!(server.dm_identity("alice").starts_with("g:"));
        let stored = server
            .history
            .latest(&key, &crate::history::Selector::Latest, 10, false);
        assert_eq!(stored.len(), 1, "the DM is replayable via CHATHISTORY");
        assert_eq!(stored[0].text, "hello");
        assert_eq!(stored[0].source, "irc.a");
        assert!(!stored[0].msgid.is_empty());
    }

    #[test]
    fn plugin_kline_action_bans_and_records_its_author() {
        use crate::plugin::Action;
        let server = test_server();
        server.apply_plugin_actions(vec![Action::Kline {
            mask: "*!*@spam.example".to_owned(),
            reason: "flooding".to_owned(),
            set_by: "plugin:guard".to_owned(),
        }]);

        assert_eq!(
            server.matches_kline("bob!u@spam.example").as_deref(),
            Some("flooding")
        );
        assert!(server.matches_kline("bob!u@good.example").is_none());
        let bans = server.bans_snapshot(None);
        assert_eq!(bans.len(), 1);
        assert_eq!(bans[0].set_by, "plugin:guard");
    }

    #[test]
    fn a_peer_may_speak_for_the_servers_it_routes() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_server(
                    "2BB",
                    RemoteServer {
                        sid: "3CC".to_owned(),
                        name: "irc.c".to_owned(),
                        uplink: "2BB".to_owned(),
                        description: "d".to_owned(),
                    }
                )
                .is_ok()
        );

        // Plugin-originated output carries the originating server's name.
        assert!(server.remote_source_authorized("2BB", "irc.c"));
        // ...but only over the route that actually leads there.
        assert!(!server.remote_source_authorized("9ZZ", "irc.c"));
        // An unknown name is still a forgery.
        assert!(!server.remote_source_authorized("2BB", "irc.nowhere"));
    }

    #[test]
    fn remote_uid_index_survives_nick_change_and_quit() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBaaa", "bob"))
                .is_none()
        );

        // Lookup by uid resolves through the index.
        assert!(server.remote_uid_authorized("2BB", "2BBaaa"));

        // A nick change re-keys the nick map but the uid index still resolves.
        assert!(server.remote_nick_change("2BBaaa", "bobby"));
        assert_eq!(server.find_remote_user("bobby").unwrap().uid, "2BBaaa");
        assert!(server.find_remote_user("bob").is_none());
        assert!(server.remote_uid_authorized("2BB", "2BBaaa"));

        // A quit clears both maps.
        server.remote_quit("2BBaaa", "gone");
        assert!(server.find_remote_user("bobby").is_none());
        assert!(!server.remote_uid_authorized("2BB", "2BBaaa"));
    }

    #[tokio::test]
    async fn a_link_whose_queue_overflows_is_closed_not_silently_lossy() {
        let (tx, mut rx) = mpsc::channel(2);
        let link = LinkHandle::new("2BB".to_owned(), "irc.b".to_owned(), "d".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        link.send(Bytes::from_static(b"A\r\n"));
        link.send(Bytes::from_static(b"B\r\n"));
        // Room for these two: the link stays up.
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), shutdown.notified())
                .await
                .is_err()
        );
        // The third does not fit (as during a long burst write): the link
        // is closed so the peer resynchronises when it relinks.
        link.send(Bytes::from_static(b"SCALLMOD g1aa 1AA BAN * a:x 1 :r\r\n"));
        tokio::time::timeout(std::time::Duration::from_secs(1), shutdown.notified())
            .await
            .expect("an overflowing link is closed");
        assert_eq!(rx.recv().await.unwrap(), Bytes::from_static(b"A\r\n"));
    }

    /// Forward a burst of `lines` from irc.b to a healthy irc.c whose queue
    /// holds `queue` lines and whose writer drains more slowly than the
    /// burst arrives; every line must arrive and irc.c must stay linked.
    async fn forward_burst_to_a_slow_link(queue: usize, lines: usize) {
        let server = test_server();
        let (bursting, _from_b) = link_handle("2BB", "irc.b");
        server.register_link(bursting);
        let (tx, mut slow_rx) = mpsc::channel(queue);
        let slow = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        let shutdown = slow.shutdown_signal();
        server.register_link(slow);

        let reader = {
            let server = server.clone();
            tokio::spawn(async move {
                for n in 0..lines {
                    server.room_on_other_links("2BB").await;
                    server.forward_to_links("2BB", &Bytes::from(format!("L{n}\r\n")));
                }
            })
        };
        // irc.c's writer drains slowly: a pause after every 32 lines.
        for n in 0..lines {
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), slow_rx.recv())
                .await
                .expect("the burst keeps flowing")
                .expect("the link stays open");
            assert_eq!(
                line,
                Bytes::from(format!("L{n}\r\n")),
                "in order, none lost"
            );
            if n % 32 == 31 {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        }
        reader.await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), shutdown.notified())
                .await
                .is_err(),
            "the slow but healthy link was closed"
        );
    }

    #[tokio::test]
    async fn a_peer_burst_waits_for_a_slow_link_instead_of_closing_it() {
        forward_burst_to_a_slow_link(LINK_ROOM_LINES * 2, LINK_ROOM_LINES * 8).await;
    }

    /// Poll `fut` once; whether it is still pending. A wait for room polls
    /// the queue every [`LINK_ROOM_POLL`]: a later poll comes after that,
    /// so it looks at the queue again rather than at a pending sleep.
    async fn poll_once<F: std::future::Future>(fut: std::pin::Pin<&mut F>) -> bool {
        let mut fut = fut;
        tokio::time::sleep(LINK_ROOM_POLL * 4).await;
        std::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx).is_pending())).await
    }

    /// Two blocks end at once on the same link, each finding room for
    /// itself but not for both: the second looks at the room only once the
    /// first is queued, waits for it to drain, and the link stays up with
    /// every line delivered.
    #[tokio::test]
    async fn blocks_ending_together_on_a_link_do_not_both_take_its_room() {
        let server = Arc::new(test_server());
        let (tx, mut rx) = mpsc::channel(10);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        server.register_link(link.clone());
        // Each, once it has room, waits a moment for the other to have it
        // too before it queues its six lines: in that moment the other
        // block must not find the room free.
        let both = Arc::new(tokio::sync::Barrier::new(2));
        let block = |name: &'static str| {
            let server = server.clone();
            let link = link.clone();
            let both = both.clone();
            tokio::spawn(async move {
                let room = server.room_on_links_for(&["3CC".to_owned()], 6).await;
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(200), both.wait()).await;
                for n in 0..6 {
                    link.send(Bytes::from(format!("{name}{n}\r\n")));
                }
                drop(room);
            })
        };
        let first = block("A");
        let second = block("B");
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let mut got = Vec::new();
        while got.len() < 12 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
                Ok(Some(line)) => got.push(String::from_utf8_lossy(&line).into_owned()),
                _ => break,
            }
        }
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(got.len(), 12, "every line arrives: {got:?}");
        // Each block arrives whole, one after the other.
        let firsts: String = got.iter().map(|l| &l[..1]).collect();
        assert!(
            firsts == "AAAAAABBBBBB" || firsts == "BBBBBBAAAAAA",
            "{firsts}"
        );
        let closed =
            tokio::time::timeout(std::time::Duration::from_millis(1), shutdown.notified()).await;
        assert!(closed.is_err(), "the link is not closed as full");
    }

    /// The room a block found is held as queue slots until the block is
    /// queued: a link's reader that looks for room for the lines it relays
    /// meanwhile finds it taken and waits, instead of filling it so that
    /// the block overflows the queue and closes the link.
    #[tokio::test]
    async fn a_block_s_room_is_not_taken_by_a_producer_that_only_looks_for_room() {
        let server = Arc::new(test_server());
        let (tx, mut rx) = mpsc::channel(10);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        server.register_link(link.clone());
        let (found, room_found) = tokio::sync::oneshot::channel();
        let block = {
            let server = server.clone();
            let link = link.clone();
            tokio::spawn(async move {
                let room = server.room_on_links_for(&["3CC".to_owned()], 6).await;
                let _ = found.send(());
                // The other producer runs before the block is queued.
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                for n in 0..6 {
                    link.send(Bytes::from(format!("B{n}\r\n")));
                }
                drop(room);
            })
        };
        room_found.await.unwrap();
        // A link's reader relaying five lines from another peer.
        let reader = {
            let server = server.clone();
            let link = link.clone();
            tokio::spawn(async move {
                server.room_on_other_links_for("2BB", 5).await;
                for n in 0..5 {
                    link.send(Bytes::from(format!("R{n}\r\n")));
                }
            })
        };
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        let mut got = Vec::new();
        while got.len() < 11 {
            match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
                Ok(Some(line)) => got.push(String::from_utf8_lossy(&line).into_owned()),
                _ => break,
            }
        }
        block.await.unwrap();
        reader.await.unwrap();
        assert_eq!(got.len(), 11, "every line arrives: {got:?}");
        let firsts: String = got.iter().map(|l| &l[..1]).collect();
        assert_eq!(firsts, "BBBBBBRRRRR");
        let closed =
            tokio::time::timeout(std::time::Duration::from_millis(1), shutdown.notified()).await;
        assert!(closed.is_err(), "the link is not closed as full");
    }

    /// Slots a block holds but leaves unused do not make the queue look
    /// stalled: a line another producer sends meanwhile waits behind them,
    /// and the link stays up.
    #[tokio::test]
    async fn a_line_sent_while_another_s_room_fills_the_queue_waits_behind_it() {
        let server = Arc::new(test_server());
        let (tx, mut rx) = mpsc::channel(4);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        server.register_link(link.clone());
        let room = server.room_on_links_for(&["3CC".to_owned()], 4).await;
        // Another task's state update, while all four slots are held.
        let other = link.clone();
        tokio::spawn(async move {
            other.send(Bytes::from_static(b"X0\r\n"));
            other.send(Bytes::from_static(b"X1\r\n"));
        })
        .await
        .unwrap();
        // The block needed one line of its room.
        link.send(Bytes::from_static(b"B0\r\n"));
        drop(room);
        let mut got = Vec::new();
        while let Ok(line) = rx.try_recv() {
            got.push(String::from_utf8_lossy(&line).into_owned());
        }
        assert_eq!(got, ["B0\r\n", "X0\r\n", "X1\r\n"]);
        let closed =
            tokio::time::timeout(std::time::Duration::from_millis(1), shutdown.notified()).await;
        assert!(closed.is_err(), "the link is not closed as full");
    }

    /// A line sent while a block takes its room, before the room is held
    /// as such, waits for it: it does not find the queue full of slots no
    /// line fills, and close the link.
    #[tokio::test]
    async fn a_line_sent_while_a_room_is_being_taken_waits_for_it() {
        let server = Arc::new(test_server());
        let (tx, mut rx) = mpsc::channel(2);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        server.register_link(link.clone());
        let sender = Arc::new(std::sync::Mutex::new(None));
        // The sender says when it finds the queue full; the reservation is
        // published only after that, so the line meets it unpublished.
        let (found_full, full) = std::sync::mpsc::channel();
        {
            let found_full = std::sync::Mutex::new(Some(found_full));
            *link.send_hook.0.lock() = Some(Box::new(move |point| {
                if point == "full"
                    && let Some(found_full) = found_full.lock().unwrap().take()
                {
                    let _ = found_full.send(());
                }
            }));
        }
        {
            let (other, sender) = (link.clone(), sender.clone());
            let mut once = true;
            let full = std::sync::Mutex::new(full);
            *link.room_hook.0.lock() = Some(Box::new(move |point| {
                if point == "reserved" && std::mem::take(&mut once) {
                    let other = other.clone();
                    *sender.lock().unwrap() = Some(std::thread::spawn(move || {
                        other.send(Bytes::from_static(b"X\r\n"));
                    }));
                    full.lock()
                        .unwrap()
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("the line finds the queue full");
                }
            }));
        }
        let room = server.room_on_links_for(&["3CC".to_owned()], 2).await;
        let sending = sender.lock().unwrap().take().expect("sent meanwhile");
        sending.join().unwrap();
        *link.send_hook.0.lock() = None;
        link.send(Bytes::from_static(b"B0\r\n"));
        link.send(Bytes::from_static(b"B1\r\n"));
        let mut got = Vec::new();
        while let Ok(line) = rx.try_recv() {
            got.push(String::from_utf8_lossy(&line).into_owned());
        }
        drop(room);
        while let Ok(line) = rx.try_recv() {
            got.push(String::from_utf8_lossy(&line).into_owned());
        }
        assert_eq!(got, ["B0\r\n", "B1\r\n", "X\r\n"]);
        let closed =
            tokio::time::timeout(std::time::Duration::from_millis(1), shutdown.notified()).await;
        assert!(closed.is_err(), "the link is not closed as full");
    }

    /// The wait for a link's gate counts against the bound of the wait for
    /// its room: a block behind another that holds the gate long does not
    /// wait for the gate and then a full bound on top.
    #[tokio::test]
    async fn the_wait_for_a_link_s_gate_counts_against_the_wait_for_its_room() {
        let server = Arc::new(test_server());
        let (tx, _rx) = mpsc::channel(2);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        server.register_link(link.clone());
        let room = server.room_on_links_for(&["3CC".to_owned()], 2).await;
        link.send(Bytes::from_static(b"A0\r\n"));
        link.send(Bytes::from_static(b"A1\r\n"));
        let holder = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(8)).await;
            drop(room);
        });
        let started = std::time::Instant::now();
        let second = server.room_on_links_for(&["3CC".to_owned()], 1).await;
        let waited = started.elapsed();
        drop(second);
        holder.await.unwrap();
        assert!(
            waited < LINK_ROOM_WAIT + std::time::Duration::from_secs(3),
            "waited {waited:?}"
        );
    }

    /// A line queued between the look at a link's room and the hold on it
    /// leaves the hold short: the block lets it go and waits for its room
    /// again, rather than overflow the queue with its last line.
    #[tokio::test]
    async fn a_block_whose_room_is_taken_before_it_holds_it_waits_again() {
        let server = Arc::new(test_server());
        let (tx, mut rx) = mpsc::channel(4);
        let sneak = tx.clone();
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        server.register_link(link.clone());
        let mut once = true;
        *link.room_hook.0.lock() = Some(Box::new(move |point| {
            if point == "room" && std::mem::take(&mut once) {
                sneak.try_send(Bytes::from_static(b"X\r\n")).unwrap();
            }
        }));
        let reader = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            let mut got = Vec::new();
            while got.len() < 5 {
                match tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv()).await {
                    Ok(Some(line)) => got.push(String::from_utf8_lossy(&line).into_owned()),
                    _ => break,
                }
            }
            got
        });
        let room = server.room_on_links_for(&["3CC".to_owned()], 4).await;
        for n in 0..4 {
            link.send(Bytes::from(format!("B{n}\r\n")));
        }
        drop(room);
        let got = reader.await.unwrap();
        assert_eq!(got.len(), 5, "every line arrives: {got:?}");
        let closed =
            tokio::time::timeout(std::time::Duration::from_millis(1), shutdown.notified()).await;
        assert!(closed.is_err(), "the link is not closed as full");
    }

    /// A block for a full queue waits for room for all of it, then arrives
    /// whole and in order behind the queued lines. It holds no slot while
    /// it waits, so another producer's line still fits, and the link stays
    /// up.
    #[tokio::test]
    async fn a_reserved_block_waits_for_room_and_arrives_whole() {
        let (tx, mut rx) = mpsc::channel(8);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "d".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        for n in 0..8 {
            link.send(Bytes::from(format!("F{n}\r\n")));
        }
        let block: Vec<Bytes> = (0..6).map(|n| Bytes::from(format!("B{n}\r\n"))).collect();
        // Polled by hand: once a poll is pending, the block is waiting.
        let mut sender = Box::pin(link.send_reserved(&block));
        assert!(poll_once(sender.as_mut()).await, "the block waits for room");
        // Free five slots, one short of the block. A waiting block holds
        // none of them: another producer still gets a slot, and the link
        // is not closed as full while it drains.
        for _ in 0..5 {
            rx.recv().await.unwrap();
        }
        assert!(poll_once(sender.as_mut()).await, "the block waits for room");
        assert_eq!(link.tx.capacity(), 5, "the waiting block holds slots");
        link.send(Bytes::from_static(b"X\r\n"));
        // Two more free slots make room for the whole block at once.
        for _ in 0..2 {
            rx.recv().await.unwrap();
        }
        sender.await;
        let mut got = Vec::new();
        while let Ok(line) = rx.try_recv() {
            got.push(line);
        }
        let want: Vec<Bytes> = ["F7", "X", "B0", "B1", "B2", "B3", "B4", "B5"]
            .iter()
            .map(|l| Bytes::from(format!("{l}\r\n")))
            .collect();
        assert_eq!(got, want);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), shutdown.notified())
                .await
                .is_err()
        );
    }

    /// A block forwarded to two links while one or the other is full holds
    /// no slot on the link with room: that link's own lines still fill its
    /// whole queue without closing it. Each link is the full one in turn,
    /// so the check holds whichever order the links are visited in. Once
    /// both have room, the block arrives whole on each.
    #[tokio::test]
    async fn a_block_waiting_on_one_link_holds_nothing_on_another() {
        let server = test_server();
        let (origin, _from_b) = link_handle("2BB", "irc.b");
        server.register_link(origin);
        let (c_tx, mut c_rx) = mpsc::channel(8);
        let c = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "c".to_owned(), c_tx);
        let (d_tx, mut d_rx) = mpsc::channel(8);
        let d = LinkHandle::new("4DD".to_owned(), "irc.d".to_owned(), "d".to_owned(), d_tx);
        let shutdowns = [c.shutdown_signal(), d.shutdown_signal()];
        // irc.c is full, irc.d has room for 6.
        for n in 0..8 {
            c.send(Bytes::from(format!("C{n}\r\n")));
        }
        for n in 0..2 {
            d.send(Bytes::from(format!("D{n}\r\n")));
        }
        server.register_link(c.clone());
        server.register_link(d.clone());
        let block: Vec<Bytes> = (0..4).map(|n| Bytes::from(format!("B{n}\r\n"))).collect();
        // Polled by hand: once a poll is pending, the block is waiting.
        let sent = block.clone();
        let mut forward = Box::pin(server.forward_reserved("2BB", 4, || sent));
        assert!(
            poll_once(forward.as_mut()).await,
            "the block waits for the full link"
        );
        assert_eq!(d.tx.capacity(), 6, "a slot is held on irc.d");
        // irc.d fills up with its own lines; then irc.c drains.
        for n in 2..8 {
            d.send(Bytes::from(format!("D{n}\r\n")));
        }
        let mut c_got = Vec::new();
        for _ in 0..8 {
            c_got.push(c_rx.recv().await.unwrap());
        }
        assert!(
            poll_once(forward.as_mut()).await,
            "the block waits for the full link"
        );
        assert_eq!(c.tx.capacity(), 8, "a slot is held on irc.c");
        let mut d_got = Vec::new();
        for _ in 0..8 {
            d_got.push(d_rx.recv().await.unwrap());
        }
        forward.await;
        for shutdown in &shutdowns {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(20), shutdown.notified())
                    .await
                    .is_err(),
                "a link with room was closed"
            );
        }
        while let Ok(line) = c_rx.try_recv() {
            c_got.push(line);
        }
        while let Ok(line) = d_rx.try_recv() {
            d_got.push(line);
        }
        assert_eq!(&c_got[8..], &block[..]);
        assert_eq!(&d_got[8..], &block[..]);
    }

    /// A link that registers while a block waits for room took its burst
    /// before the block's change: it gets the block live instead.
    #[tokio::test]
    async fn a_link_that_registers_during_the_wait_gets_the_block() {
        let server = test_server();
        let (origin, _from_b) = link_handle("2BB", "irc.b");
        server.register_link(origin);
        let (c_tx, mut c_rx) = mpsc::channel(8);
        let c = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "c".to_owned(), c_tx);
        for n in 0..8 {
            c.send(Bytes::from(format!("C{n}\r\n")));
        }
        server.register_link(c);
        let block: Vec<Bytes> = (0..4).map(|n| Bytes::from(format!("B{n}\r\n"))).collect();
        let sent = block.clone();
        let mut forward = Box::pin(server.forward_reserved("2BB", 4, || sent));
        assert!(
            poll_once(forward.as_mut()).await,
            "the block waits for the full link"
        );
        // irc.d links now: its burst cannot hold the change yet.
        let (late, mut late_rx) = link_handle("4DD", "irc.d");
        server.register_link(late);
        for _ in 0..8 {
            c_rx.recv().await.unwrap();
        }
        forward.await;
        let mut got = Vec::new();
        while let Ok(line) = late_rx.try_recv() {
            got.push(line);
        }
        assert_eq!(got, block, "the late link missed the block");
    }

    /// Slots a multi-link reservation takes and then gives back do not make
    /// a send meanwhile close the link: it waits for the reservation.
    #[tokio::test]
    async fn a_reservation_given_back_does_not_close_the_link() {
        let (tx, mut rx) = mpsc::channel(2);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "c".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        link.tentative.fetch_add(1, Ordering::SeqCst);
        let held = link.tx.try_reserve_many(2).unwrap();
        let sender = {
            let link = link.clone();
            std::thread::spawn(move || link.send(Bytes::from_static(b"X\r\n")))
        };
        // Give the slots back only once the send has found the queue full
        // while the reservation was tentative.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while link.tentative_waits.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline && !sender.is_finished(),
                "the send did not wait for the reservation"
            );
            std::thread::yield_now();
        }
        // Given back as `hold_on_all` does: the slots, then the give-back
        // count, then the pending mark.
        drop(held);
        link.given_back.fetch_add(1, Ordering::SeqCst);
        link.tentative.fetch_sub(1, Ordering::SeqCst);
        sender.join().unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), shutdown.notified())
                .await
                .is_err(),
            "the link was closed"
        );
        assert_eq!(rx.try_recv().ok(), Some(Bytes::from_static(b"X\r\n")));
    }

    /// Two reservations given back one after the other, each in the gap
    /// between a send's looks at the queue, do not close the link either.
    #[tokio::test]
    async fn two_reservations_given_back_in_turn_do_not_close_the_link() {
        let (tx, mut rx) = mpsc::channel(2);
        let link = LinkHandle::new("3CC".to_owned(), "irc.c".to_owned(), "c".to_owned(), tx);
        let shutdown = link.shutdown_signal();
        let reserve = |link: &LinkHandle| {
            link.tentative.fetch_add(1, Ordering::SeqCst);
            let tx = link.tx.clone();
            vec![
                tx.clone().try_reserve_owned().unwrap(),
                tx.try_reserve_owned().unwrap(),
            ]
        };
        let give_back = |link: &LinkHandle, held: &mut Vec<mpsc::OwnedPermit<Bytes>>| {
            held.clear();
            link.given_back.fetch_add(1, Ordering::SeqCst);
            link.tentative.fetch_sub(1, Ordering::SeqCst);
        };
        let mut held = reserve(&link);
        // The script, run by the sending thread at each point: the first
        // reservation goes before the send looks at `tentative`; the second
        // takes the room before the send looks again, and goes before the
        // send looks at `tentative` a second time.
        let mut step = 0;
        let script = {
            let link = link.clone();
            move |point: &str| {
                step += 1;
                match (step, point) {
                    (1, "full") => give_back(&link, &mut held),
                    (2, "retry") => held = reserve(&link),
                    (3, "full") => give_back(&link, &mut held),
                    _ => {}
                }
            }
        };
        *link.send_hook.0.lock() = Some(Box::new(script));
        link.send(Bytes::from_static(b"X\r\n"));
        *link.send_hook.0.lock() = None;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(20), shutdown.notified())
                .await
                .is_err(),
            "the link was closed"
        );
        assert_eq!(rx.try_recv().ok(), Some(Bytes::from_static(b"X\r\n")));
    }

    #[tokio::test]
    async fn a_netjoin_larger_than_the_link_queue_keeps_a_slow_link_up() {
        // The production queue, and a burst three times its size.
        let queue = crate::link::LINK_SENDQ;
        forward_burst_to_a_slow_link(queue, queue * 3).await;
    }

    fn link_handle(sid: &str, name: &str) -> (LinkHandle, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(256);
        (
            LinkHandle::new(sid.to_owned(), name.to_owned(), "d".to_owned(), tx),
            rx,
        )
    }

    /// Two servers that are not linked can register a name in the same
    /// millisecond. Once one of the accounts has taken the place of the
    /// other, a login to that one has ended, and a device of its owner does
    /// not join the user of the other.
    #[test]
    fn logins_to_two_accounts_made_at_the_same_time_are_not_the_same() {
        let server = test_server();
        server.set_multiclient_policy(crate::config::MulticlientConfig {
            enabled: true,
            ..Default::default()
        });
        let accounts = &server.accounts;
        accounts.register("zoe", pw("pw"), None, None).unwrap();
        let ours = accounts.record("zoe").unwrap();
        let mut theirs = ours.clone();
        theirs.id = ours.id.map(|id| id ^ 1);
        let login = |record: &crate::account::AccountRecord| Login {
            account: "zoe".to_owned(),
            key: Some(record.key()),
            began: server.config_removals(),
        };
        let (user, _rx) = local_in_channel(&server, 1, "zoe", "#g", false);
        let (device, _device_rx) = local_in_channel(&server, 2, "zoe2", "#h", false);
        for (now, other) in [(&ours, &theirs), (&theirs, &ours)] {
            assert!(accounts.take_managed("zoe", None).is_some());
            accounts.restore_record(now.clone());
            assert!(!server.login_ended(&login(now)));
            assert!(server.login_ended(&login(other)));
            for (first, second) in [(now, other), (other, now), (other, other)] {
                assert!(user.log_in(login(first), |_| true));
                assert!(device.log_in(login(second), |_| true));
                assert!(server.multiclient_target(&device).is_none());
                assert!(!server.attach_device(&user, &device));
            }
            // Two logins to the one that is there are.
            assert!(user.log_in(login(now), |_| true));
            assert!(device.log_in(login(now), |_| true));
            let target = server.multiclient_target(&device);
            assert_eq!(target.map(|t| t.id), Some(user.id));
        }
    }

    /// A configured account hides a registered one of the same name. When it
    /// goes, its login is not one to the registered account.
    #[test]
    fn a_login_to_a_removed_account_is_not_one_to_its_namesake() {
        let dir = tempfile::tempdir().unwrap();
        let (store, records) =
            ChanRegStore::open(&dir.path().join("chanreg.sqlite3").display().to_string()).unwrap();
        let server = test_server();
        server.attach_chanreg(store, records).unwrap();
        server
            .accounts
            .register("Bob", pw("registered"), None, None)
            .unwrap();
        assert!(server.persist_account("bob"));
        let registered = server.accounts.info("bob").unwrap().key;
        let config = |names: &[&str]| {
            let accounts: String = names
                .iter()
                .map(|n| format!("[[accounts]]\nname = \"{n}\"\npassword = \"configured\"\n"))
                .collect();
            Config::from_toml(&format!(
                "[server]\nname = \"irc.a\"\nnetwork = \"N\"\ntls_bind = \"127.0.0.1:0\"\n\
                 [tls]\nself_signed_dev = true\n\
                 [persistence]\npath = \"{}\"\n{accounts}",
                dir.path().join("ferrixd.db").display()
            ))
            .unwrap()
        };
        server.apply_config(&config(&["bob"])).unwrap();
        let configured = server.accounts.info("bob").unwrap().key;
        assert_ne!(configured, registered);
        let [own, namesake] = [registered, configured].map(|created| {
            let issued = server.web_tokens.issue("bob", created, now_millis());
            issued.unwrap().0
        });
        let first = server.config_removals();
        assert!(!server.config_login_ended("bob", Some(configured), first));
        // One that was checked while the accounts were read again is fine.
        assert!(!server.config_login_ended("bob", None, first));

        server.apply_config(&config(&[])).unwrap();
        assert_eq!(server.accounts.info("bob").unwrap().key, registered);
        // Neither are the upload tokens of one those of the other.
        assert!(server.web_tokens.check(&own).is_some());
        assert!(server.web_tokens.check(&namesake).is_none());
        assert!(server.config_login_ended("BOB", Some(configured), first));
        assert!(server.config_login_ended("bob", None, first));
        assert!(!server.config_login_ended("bob", Some(registered), first));
        assert!(!server.config_login_ended("alice", Some(configured), first));

        server.apply_config(&config(&["bob"])).unwrap();
        // Back: a new login is one to it, the earlier one is not.
        let second = server.config_removals();
        assert!(!server.config_login_ended("bob", Some(configured), second));
        assert!(server.config_login_ended("bob", Some(configured), first));
        // That others are taken out does not matter.
        server.apply_config(&config(&["bob", "eve"])).unwrap();
        server.apply_config(&config(&["bob"])).unwrap();
        assert!(!server.config_login_ended("bob", Some(configured), second));
        assert!(server.config_login_ended("eve", Some(configured), second));
    }

    /// `ACCOUNT DROP` deletes the account whose password was given, with that
    /// password, and no other one that has the name by then.
    #[test]
    fn a_checked_deletion_is_for_the_account_that_was_checked() {
        let server = test_server();
        let accounts = &server.accounts;
        let password = pw("secret");
        let check = || accounts.verify_login_checked("bob", password).unwrap().2;
        accounts.register("bob", password, None, None).unwrap();
        let checked = check();
        assert!(checked.is_some());
        accounts.change_password("bob", pw("changed")).unwrap();
        let drop = |checked| server.drop_account_checked("bob", checked);
        assert_eq!(drop(checked.as_ref()), AccountDrop::Refused);
        accounts.change_password("bob", password).unwrap();
        let checked = check();
        assert!(server.drop_account("bob", None, false));
        accounts.register("bob", password, None, None).unwrap();
        assert_eq!(drop(checked.as_ref()), AccountDrop::Refused);
        assert!(accounts.exists("bob"));
        assert_eq!(drop(check().as_ref()), AccountDrop::Dropped);
        assert!(!accounts.exists("bob"));
    }

    #[test]
    fn account_sync_is_last_writer_wins_and_spares_config_accounts() {
        let server = test_server();
        server
            .accounts
            .register("Alice", pw("pw"), None, None)
            .expect("registers");
        let mine = server.accounts.record("alice").expect("managed");

        // An older remote copy is ignored; a newer one replaces ours.
        let mut older = mine.clone();
        older.email = Some("old@example.test".to_owned());
        older.updated_ms = mine.updated_ms - 1;
        assert!(!server.apply_remote_account("Alice", older.updated_ms, &older.encode_fields()));
        let mut newer = mine.clone();
        newer.email = Some("new@example.test".to_owned());
        newer.updated_ms = mine.updated_ms + 10;
        assert!(server.apply_remote_account("Alice", newer.updated_ms, &newer.encode_fields()));
        assert_eq!(
            server
                .accounts
                .info("alice")
                .and_then(|i| i.email)
                .as_deref(),
            Some("new@example.test")
        );
        // A drop that predates the latest change does not undo it...
        assert!(!server.drop_account("Alice", Some(newer.updated_ms - 1), false));
        // ...one that follows it does.
        assert!(server.drop_account("Alice", Some(newer.updated_ms), false));
        assert!(!server.accounts.exists("alice"));

        // A config-seeded account is never overwritten by the network.
        server
            .accounts
            .set_password("root", pw("seed"))
            .expect("seeded");
        let hijack = crate::account::AccountRecord {
            updated_ms: u64::MAX,
            ..newer
        };
        assert!(!server.apply_remote_account("root", u64::MAX, &hijack.encode_fields()));
        assert!(server.accounts.verify_password("root", pw("seed")).is_ok());
    }

    #[test]
    fn a_record_from_a_1_5_peer_keeps_passkeys_and_profile() {
        let server = test_server();
        server
            .accounts
            .register("Alice", pw("pw"), None, None)
            .expect("registers");
        server.accounts.update_managed("alice", |r| {
            r.user_handle = Some("aGFuZGxl".to_owned());
            r.profile = [("pronouns".to_owned(), "she/her".to_owned())].into();
        });
        let mine = server.accounts.record("alice").expect("managed");

        // A 1.5 server's record (no extensions marker, no 1.6 fields)
        // changes the e-mail and leaves the 1.6 fields alone.
        let mut legacy = mine.clone();
        legacy.email = Some("new@example.test".to_owned());
        legacy.updated_ms = mine.updated_ms + 10;
        let fields: String = legacy
            .encode_fields()
            .split(';')
            .filter(|p| !["x=", "uh=", "pf=", "pk="].iter().any(|k| p.starts_with(k)))
            .collect::<Vec<_>>()
            .join(";");
        assert!(!crate::account::AccountRecord::carries_extensions(&fields));
        assert!(server.apply_remote_account("Alice", legacy.updated_ms, &fields));
        let after = server.accounts.record("alice").expect("managed");
        assert_eq!(after.email.as_deref(), Some("new@example.test"));
        assert_eq!(after.user_handle.as_deref(), Some("aGFuZGxl"));
        assert_eq!(
            after.profile.get("pronouns").map(String::as_str),
            Some("she/her")
        );

        // A 1.6 record that clears the profile does clear it.
        let mut cleared = after.clone();
        cleared.profile.clear();
        cleared.updated_ms = after.updated_ms + 10;
        assert!(server.apply_remote_account("Alice", cleared.updated_ms, &cleared.encode_fields()));
        assert!(server.accounts.profile("alice").is_empty());

        // A legacy record of another account of the same name (dropped and
        // registered again on the 1.5 side) does not inherit ours.
        server.accounts.update_managed("alice", |r| {
            r.profile = [("pronouns".to_owned(), "she/her".to_owned())].into();
        });
        let mut other = server.accounts.record("alice").expect("managed");
        (other.id, other.created_ms) = (None, other.created_ms + 1);
        other.updated_ms += 100;
        let fields: String = other
            .encode_fields()
            .split(';')
            .filter(|p| !["x=", "uh=", "pf=", "pk="].iter().any(|k| p.starts_with(k)))
            .collect::<Vec<_>>()
            .join(";");
        assert!(server.apply_remote_account("Alice", other.updated_ms, &fields));
        let after = server.accounts.record("alice").expect("managed");
        assert!(after.profile.is_empty() && after.user_handle.is_none());
    }

    #[test]
    fn managed_accounts_are_burst_to_a_new_peer() {
        let server = test_server();
        server
            .accounts
            .register("Bob", pw("pw"), None, None)
            .expect("registers");
        let (b, mut b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("link registers");
        server.burst_to_peer("2BB");
        let burst = drain_link(&mut b_rx);
        assert!(burst.contains("SACCT Bob "), "{burst}");
    }

    /// An account that takes the name while the one before is being deleted
    /// keeps the channels that it left, also if it was made at the same time.
    #[test]
    fn deleting_an_account_spares_the_channels_of_the_next_one() {
        let server = test_server();
        for later_ms in [0, 1_000] {
            let register = |name: &str| server.accounts.register(name, pw("pw"), None, None);
            register("bob").unwrap();
            let bob = server.accounts.record("bob").unwrap();
            let left = |name: &str| vec![name.to_owned()];
            server.remember_account_channels("bob", bob.key(), left("#secret"));
            let mut next = bob.clone();
            next.id = bob.id.map(|id| id ^ 1);
            next.created_ms += later_ms;
            // The deletion stops here: the account is gone, its channels
            // are not yet.
            let marker = "a\0bob".to_owned();
            server.read_markers.entry(marker.clone()).or_default();
            let held = server.read_markers.get_mut(&marker);
            std::thread::scope(|threads| {
                let deletion = threads.spawn(|| server.drop_account("bob", None, true));
                let started = std::time::Instant::now();
                while server.accounts.info("bob").is_some() {
                    assert!(started.elapsed().as_secs() < 10, "not deleted");
                    std::thread::yield_now();
                }
                server.accounts.restore_record(next.clone());
                server.remember_account_channels("bob", next.key(), left("#mine"));
                drop(held);
                assert!(deletion.join().unwrap());
            });
            let take = |made| server.take_account_channels("bob", made);
            assert!(take(bob.key()).is_empty(), "{later_ms}");
            assert_eq!(take(next.key()), ["#mine"], "{later_ms}");
            assert!(server.drop_account("bob", None, true));
        }
    }

    /// What logs out the sessions of an account that is gone (or reset)
    /// leaves one alone that by then is logged in to the next account of the
    /// name.
    #[test]
    fn the_end_of_an_account_spares_the_sessions_of_the_next_one() {
        let server = test_server();
        let accounts = &server.accounts;
        accounts.register("zoe", pw("pw"), None, None).unwrap();
        let first = accounts.record("zoe").unwrap();
        assert!(server.drop_account("zoe", None, false));
        let other = |nth: u64| crate::account::AccountRecord {
            id: first.id.map(|id| id ^ nth),
            created_ms: first.created_ms + nth,
            updated_ms: first.updated_ms + nth,
            ..first.clone()
        };
        let mut reset = first.clone();
        reset.updated_ms += 1;
        reset.reset_ms = reset.updated_ms;
        let mut unverified = other(1);
        unverified.verified = false;
        let mut no_longer = unverified.clone();
        (no_longer.id, no_longer.created_ms) = (first.id, first.created_ms);
        let next = other(2);
        let apply = |r: &crate::account::AccountRecord| {
            server.apply_remote_account("zoe", r.updated_ms, &r.encode_fields())
        };
        let (session, _rx) = local_in_channel(&server, 1, "zoe", "#g", false);
        for (case, change) in [
            ("replaced", Some(other(1))),
            ("replaced by one that is not verified", Some(unverified)),
            ("no longer verified", Some(no_longer)),
            ("reset", Some(reset)),
            ("deleted", None),
        ] {
            let end = || match &change {
                Some(record) => apply(record),
                None => server.drop_account("zoe", None, false),
            };
            for goes_on in [false, true] {
                accounts.restore_record(first.clone());
                let login = Login {
                    account: "zoe".to_owned(),
                    key: Some(first.key()),
                    began: 0,
                };
                assert!(session.log_in(login, |_| true));
                // The end of the account waits here, for this session.
                let mut held = session.data.lock();
                std::thread::scope(|threads| {
                    let ending = threads.spawn(end);
                    let started = std::time::Instant::now();
                    let before = Some(first.updated_ms);
                    while accounts.record("zoe").map(|r| r.updated_ms) == before {
                        assert!(started.elapsed().as_secs() < 10, "{case}");
                        std::thread::yield_now();
                    }
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    if goes_on {
                        if change.is_some() {
                            assert!(accounts.apply_record(next.clone(), true));
                        } else {
                            accounts.restore_record(next.clone());
                        }
                        held.account_key = Some(next.key());
                    }
                    drop(held);
                    assert!(ending.join().unwrap(), "{case}");
                });
                assert_eq!(session.take_forced_logout(), !goes_on, "{case}");
                assert!(accounts.take_managed("zoe", None).is_some() || !goes_on);
            }
        }
    }

    #[test]
    fn dropping_an_account_erases_the_dms_it_wrote() {
        let server = test_server();
        let dm = |account: &str, text: &str| {
            Arc::new(crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: server.history.next_msgid(),
                time_ms: now_millis(),
                source: format!("{account}!u@h"),
                account: Some(account.to_owned()),
                kind: crate::history::MessageKind::PrivMsg,
                target: "x".to_owned(),
                text: text.to_owned(),
            })
        };
        let key = crate::history::pair_key("alice", "bob");
        server.history.record(&key, dm("Alice", "secret"));
        server.history.record(&key, dm("Bob", "reply"));
        server.history.record("#chan", dm("Alice", "public"));
        assert_eq!(server.history.erase_account_dms("alice"), 1);
        let left = server
            .history
            .latest(&key, &crate::history::Selector::Latest, 10, true);
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].text, "reply");
        assert_eq!(
            server
                .history
                .latest("#chan", &crate::history::Selector::Latest, 10, true)
                .len(),
            1
        );
    }

    #[test]
    fn netsplit_holds_departing_nicks_when_the_delay_is_on() {
        let server = test_server();
        server.nicks.set_policy(crate::config::NickConfig {
            delay_secs: 30,
            ..Default::default()
        });
        let (b, _b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("link registers");
        server.register_remote_user(remote("2BB", "2BBAAAAAB", "bob"));
        server.drop_link("2BB");
        assert!(server.nicks.blocks("bob", None));
        assert!(!server.nicks.blocks("carol", None));
    }

    #[test]
    fn network_wide_services_burst_and_split_with_their_server() {
        let server = test_server();
        // A local network-wide service and a local-only one.
        for (name, dist) in [("stats", "*"), ("local", "*.lan")] {
            server.services.insert(
                name.to_owned(),
                crate::service::ServiceInfo {
                    name: name.to_owned(),
                    sid: server.info.sid.clone(),
                    server: server.info.name.clone(),
                    distribution: dist.to_owned(),
                    kind: "0".to_owned(),
                    info: "x".to_owned(),
                    local_id: Some(7),
                },
            );
        }
        let (b, mut b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("link registers");
        server.burst_to_peer("2BB");
        let burst = drain_link(&mut b_rx);
        assert!(burst.contains("SVC 1AA stats 0 :x"), "{burst}");
        assert!(
            !burst.contains("local"),
            "local-only service leaked: {burst}"
        );

        // A service announced by the peer is known until the peer splits.
        assert!(server.accept_remote_service("2BB", "remote", "0", "r"));
        assert!(!server.accept_remote_service("2BB", "remote", "0", "r"));
        assert!(server.services.find("remote").is_some());
        server.drop_link("2BB");
        assert!(server.services.find("remote").is_none());
        assert!(server.services.find("stats").is_some());
    }

    #[test]
    fn squit_resolves_by_sid_or_name_and_notifies_peer() {
        let server = test_server();
        let (b, mut b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("link registers");

        // Resolvable by SID and by name (case-insensitive); unknown names miss.
        assert!(server.direct_link("2BB").is_some());
        assert!(server.direct_link("IRC.B").is_some());
        assert!(server.direct_link("irc.nope").is_none());

        // SQUIT by name returns the peer name and queues an SQUIT to the peer.
        let name = server.squit_link("irc.b", "bye now");
        assert_eq!(name.as_deref(), Some("irc.b"));
        let frame = b_rx.try_recv().expect("peer should receive an SQUIT frame");
        let text = String::from_utf8_lossy(&frame);
        assert!(text.contains("SQUIT"), "not an SQUIT: {text}");
        assert!(text.contains("bye now"), "reason missing: {text}");

        // SQUIT of an unknown server reports nothing to tear down.
        assert!(server.squit_link("irc.nope", "x").is_none());
    }

    #[test]
    fn link_client_config_absent_until_attached_then_replaceable() {
        // The outbound-link TLS config is a reloadable slot: absent on a server
        // with no TLS attached, populated by the (now unconditional) startup
        // attach, and swapped wholesale by `REHASH` so reconnects present the
        // freshly reloaded certificate rather than the one captured at spawn.
        let dev_tls = crate::config::TlsConfig {
            cert: None,
            key: None,
            self_signed_dev: true,
            dev_hostnames: vec!["localhost".to_owned()],
            reload_interval_secs: 0,
            acme: None,
            hsts_max_age_secs: None,
            post_quantum: Default::default(),
        };
        let server = test_server();
        assert!(server.link_client_config().is_none());

        let first = crate::tls::build_link_client_config(&dev_tls).unwrap();
        server.attach_link_client(first.clone());
        let stored = server.link_client_config().expect("link client attached");
        assert!(Arc::ptr_eq(&stored, &first));

        // A rebuild (as REHASH performs) replaces the stored Arc; the accessor
        // hands out the new one, so `run_outbound`'s per-attempt read reconnects
        // with the reloaded material.
        let second = crate::tls::build_link_client_config(&dev_tls).unwrap();
        server.attach_link_client(second.clone());
        let reloaded = server.link_client_config().expect("link client reloaded");
        assert!(Arc::ptr_eq(&reloaded, &second));
        assert!(!Arc::ptr_eq(&reloaded, &first));
    }

    #[test]
    fn loop_forming_links_are_refused() {
        let server = test_server();

        // Our own identity can never link to us.
        let (own_sid, _rx) = link_handle("1AA", "irc.elsewhere");
        assert!(server.try_register_link(own_sid).is_err());
        let (own_name, _rx) = link_handle("9ZZ", "irc.a");
        assert!(server.try_register_link(own_name).is_err());

        // First link to 2BB registers fine…
        let (b, _b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("first link registers");

        // …a second connection claiming the same SID or name is a loop.
        let (b_again, _rx) = link_handle("2BB", "irc.b2");
        assert!(server.try_register_link(b_again).is_err());
        let (b_name, _rx) = link_handle("4DD", "IRC.B");
        assert!(
            server.try_register_link(b_name).is_err(),
            "server names are unique case-insensitively"
        );

        // A server known via 2BB (multi-hop) cannot also link directly.
        server
            .accept_remote_server(
                "2BB",
                RemoteServer {
                    sid: "3CC".to_owned(),
                    name: "irc.c".to_owned(),
                    uplink: "2BB".to_owned(),
                    description: "C".to_owned(),
                },
            )
            .expect("introduction via 2BB accepted");
        let (c_direct, _rx) = link_handle("3CC", "irc.c");
        assert!(
            server.try_register_link(c_direct).is_err(),
            "a direct link to a server already reachable via a peer closes a cycle"
        );

        // And the reverse: an introduction of an already-linked SID from a
        // different peer is a detected cycle.
        let (d, _d_rx) = link_handle("4DD", "irc.d");
        server.try_register_link(d).expect("second peer registers");
        assert!(
            server
                .accept_remote_server(
                    "4DD",
                    RemoteServer {
                        sid: "2BB".to_owned(),
                        name: "irc.b-again".to_owned(),
                        uplink: "4DD".to_owned(),
                        description: "B".to_owned(),
                    },
                )
                .is_err(),
            "an introduction of a directly-linked SID via another peer is a cycle"
        );
        assert!(
            server
                .accept_remote_server(
                    "4DD",
                    RemoteServer {
                        sid: "5EE".to_owned(),
                        name: "irc.c".to_owned(),
                        uplink: "4DD".to_owned(),
                        description: "C".to_owned(),
                    },
                )
                .is_err(),
            "a name collision under a fresh SID is still a cycle"
        );
    }

    #[test]
    fn split_remote_server_removes_whole_subtree_and_drop_link_propagates_squit() {
        let server = test_server();
        let (b, _b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("link registers");
        let (d, mut d_rx) = link_handle("4DD", "irc.d");
        server.try_register_link(d).expect("link registers");

        // Topology behind 2BB: 2BB → 3CC → 5EE, with a user on each.
        for (sid, uplink, name) in [("3CC", "2BB", "irc.c"), ("5EE", "3CC", "irc.e")] {
            server
                .accept_remote_server(
                    "2BB",
                    RemoteServer {
                        sid: sid.to_owned(),
                        name: name.to_owned(),
                        uplink: uplink.to_owned(),
                        description: String::new(),
                    },
                )
                .expect("introduction accepted");
        }
        assert!(server.route_authorize("2BB", "2BB"));
        for (sid, uid, nick) in [
            ("2BB", "2BBu1", "berta"),
            ("3CC", "3CCu1", "carla"),
            ("5EE", "5EEu1", "emil"),
        ] {
            assert!(server.accept_remote_user(remote(sid, uid, nick)).is_none());
        }

        // A downstream SQUIT of 3CC takes 5EE with it, but 2BB stays.
        server.split_remote_server("3CC", "split");
        assert!(server.find_remote_user("carla").is_none());
        assert!(server.find_remote_user("emil").is_none());
        assert!(server.find_remote_user("berta").is_some());
        assert!(server.route_owner("3CC").is_none());
        assert!(server.route_owner("5EE").is_none());

        // 3CC can now legitimately re-link through 4DD (no stale route).
        assert!(
            server
                .accept_remote_server(
                    "4DD",
                    RemoteServer {
                        sid: "3CC".to_owned(),
                        name: "irc.c".to_owned(),
                        uplink: "4DD".to_owned(),
                        description: String::new(),
                    },
                )
                .is_ok()
        );

        // Dropping the 2BB link quits its users and tells 4DD via SQUIT.
        server.drop_link("2BB");
        assert!(server.find_remote_user("berta").is_none());
        let mut sent = String::new();
        while let Ok(bytes) = d_rx.try_recv() {
            sent.push_str(&String::from_utf8_lossy(&bytes));
        }
        assert!(
            sent.contains("SQUIT 2BB"),
            "remaining links must learn about the split: {sent:?}"
        );
    }

    /// Drain all currently-queued lines from a client mailbox into one string.
    fn drain_mailbox(rx: &mut MailboxRx) -> String {
        let mut out = String::new();
        while let Ok(msg) = rx.try_recv() {
            if let Outbound::Line(bytes) = msg {
                out.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
        out
    }

    #[test]
    fn bool_mode_table_drives_letters_and_render() {
        // Single source of truth: the advertised letters and a full render match
        // the table exactly, so ISUPPORT/MYINFO/apply/render cannot drift.
        assert_eq!(bool_mode_letters(), "CEMWacimnpqst");
        // Each is stored in a bit of its own.
        let bits = BOOL_MODES.iter().fold(0, |all, m| all | m.persist_bit);
        assert_eq!(bits.count_ones() as usize, BOOL_MODES.len());
        // Explicit all-off state (channels default to +nt, so don't use Default).
        let mut modes = ChannelModes {
            no_external: false,
            topic_lock: false,
            moderated: false,
            invite_only: false,
            secret: false,
            private: false,
            quiet: false,
            anonymous: false,
            no_ctcp: false,
            no_colors: false,
            encrypted: false,
            account_to_speak: false,
            no_previews: false,
            key: None,
            limit: None,
        };
        for bm in BOOL_MODES {
            (bm.set)(&mut modes, true);
            assert!((bm.get)(&modes), "get/set mismatch for +{}", bm.letter);
        }
        let (flags, _) = modes.render(false);
        assert_eq!(flags, "+CEMWacimnpqst");
    }

    #[test]
    fn s2s_federation_reaches_local_members() {
        let server = test_server(); // our SID is "1AA"

        // A local, registered client "alice" sitting in #global.
        let (alice, mut alice_rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        {
            let mut d = alice.data.lock();
            d.nick = "alice".to_owned();
            d.user = "alice".to_owned();
            d.host = "h".to_owned();
            d.registered = true;
            d.channels.insert("#global".to_owned());
        }
        server.claim_nick(&server.fold("alice"), &alice);
        let (channel, _) = server.get_or_create_channel("#global", "#global");
        channel.data.lock().members.insert(
            alice.id,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );

        // A peer 2BB introduces remote user "bob" and joins #global.
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBbob", "bob"))
                .is_none()
        );
        server.remote_join("#global", "2BBbob", MemberPrefix::default(), 0);
        let joined = drain_mailbox(&mut alice_rx);
        assert!(
            joined.contains("JOIN") && joined.contains("bob"),
            "local member never saw the remote JOIN: {joined:?}"
        );

        // A channel message from bob reaches alice.
        server.deliver_channel_message(
            "2BB", "bob!u@h", "#global", false, None, None, None, "hi all",
        );
        let msg = drain_mailbox(&mut alice_rx);
        assert!(
            msg.contains("PRIVMSG #global") && msg.contains("hi all"),
            "local member never saw the remote message: {msg:?}"
        );

        // Bob renames; alice sees the NICK.
        assert!(server.remote_nick_change("2BBbob", "bobby"));
        let nick = drain_mailbox(&mut alice_rx);
        assert!(
            nick.contains("NICK") && nick.contains("bobby"),
            "local member never saw the remote NICK: {nick:?}"
        );

        // Bob quits; alice sees the QUIT and the remote membership is purged.
        server.remote_quit("2BBbob", "gone");
        let quit = drain_mailbox(&mut alice_rx);
        assert!(
            quit.contains("QUIT"),
            "local member never saw the remote QUIT: {quit:?}"
        );
        assert!(channel.data.lock().remote_members.is_empty());
    }

    #[test]
    fn s2s_origin_enforcement() {
        let server = test_server(); // our SID is "1AA"

        // A peer owns its own SID and any SID it first announces behind it.
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(server.route_authorize("2BB", "3CC"));
        // A different peer cannot claim a SID another peer already routes.
        assert!(!server.route_authorize("2DD", "3CC"));
        // No peer may ever speak for our own SID.
        assert!(!server.route_authorize("2BB", "1AA"));

        // A user introduced on 2BB is actionable only by 2BB.
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBaaa", "bob"))
                .is_none()
        );
        assert!(server.remote_uid_authorized("2BB", "2BBaaa"));
        assert!(!server.remote_uid_authorized("2DD", "2BBaaa"));
        assert!(!server.remote_uid_authorized("2BB", "9ZZzzz")); // unknown uid

        // Message sources are validated the same way.
        assert!(server.remote_source_authorized("2BB", "bob!u@h"));
        assert!(!server.remote_source_authorized("2DD", "bob!u@h"));

        // A split drops the peer's routes so its SIDs can be re-announced later.
        server.drop_link("2BB");
        assert!(server.route_authorize("2DD", "3CC"));
    }

    #[test]
    fn join_guard_blocks_reap_until_join_completes() {
        let server = test_server();
        let folded = "#g".to_owned();

        let (channel, created, guard) = server.begin_join(&folded, "#g");
        assert!(created);
        // The channel is empty (the member has not been inserted yet), but a
        // concurrent reap MUST NOT delete it while the join is in flight.
        server.reap_channel(&folded);
        assert!(
            server.find_channel(&folded).is_some(),
            "reap removed a channel mid-join (the split-brain race)"
        );

        // Once the join finishes, dropping the guard reaps the still-empty
        // channel (this join was rejected, so no member remains).
        drop(guard);
        assert!(
            server.find_channel(&folded).is_none(),
            "empty channel not reaped after the join guard dropped"
        );
        let _ = channel;
    }

    #[test]
    fn remote_collision_resolves_by_smaller_uid() {
        let server = test_server();

        // First arrival: no collision.
        assert!(
            server
                .accept_remote_user(remote("1BB", "1BBaaa", "dup"))
                .is_none()
        );
        assert_eq!(server.find_remote_user("dup").unwrap().uid, "1BBaaa");

        // A larger UID loses: a KILL is returned and the incumbent stays.
        let verdict = server.accept_remote_user(remote("1CC", "1CCaaa", "dup"));
        assert!(matches!(
            verdict,
            Some(crate::s2s::LinkMessage::Kill { .. })
        ));
        assert_eq!(server.find_remote_user("dup").unwrap().uid, "1BBaaa");

        // A smaller UID wins: it replaces the incumbent, no KILL returned.
        assert!(
            server
                .accept_remote_user(remote("1AA", "1AAaaa", "dup"))
                .is_none()
        );
        assert_eq!(server.find_remote_user("dup").unwrap().uid, "1AAaaa");
    }

    #[test]
    fn remote_reintroduction_refreshes_without_kill() {
        let server = test_server();
        assert!(
            server
                .accept_remote_user(remote("1BB", "1BBaaa", "dup"))
                .is_none()
        );
        // Same UID again (e.g. a re-burst) is not a collision.
        assert!(
            server
                .accept_remote_user(remote("1BB", "1BBaaa", "dup"))
                .is_none()
        );
    }

    /// Set up a local registered client as a member of `chan`.
    fn local_in_channel(
        server: &Arc<Server>,
        id: u64,
        nick: &str,
        chan: &str,
        op: bool,
    ) -> (Arc<ClientEntry>, MailboxRx) {
        let (entry, rx) = ClientEntry::new(id, "127.0.0.1".to_owned(), 64);
        {
            let mut d = entry.data.lock();
            d.nick = nick.to_owned();
            d.user = nick.to_owned();
            d.host = "h".to_owned();
            d.registered = true;
            d.channels.insert(server.fold(chan));
        }
        server.claim_nick(&server.fold(nick), &entry);
        let (channel, _) = server.get_or_create_channel(&server.fold(chan), chan);
        channel.data.lock().members.insert(
            id,
            Member {
                entry: entry.clone(),
                prefix: MemberPrefix { op, voice: false },
            },
        );
        (entry, rx)
    }

    /// A local registered client in no channel, and its mailbox.
    fn local_client(server: &Arc<Server>, id: u64, nick: &str) -> (Arc<ClientEntry>, MailboxRx) {
        let (entry, rx) = ClientEntry::new(id, "127.0.0.1".to_owned(), 64);
        {
            let mut d = entry.data.lock();
            d.nick = nick.to_owned();
            d.user = nick.to_owned();
            d.host = "h".to_owned();
            d.registered = true;
        }
        server.claim_nick(&server.fold(nick), &entry);
        (entry, rx)
    }

    /// A plugin host whose private-message hook blocks every message, or
    /// rewrites each to `[dm]`; private messages exposed to it.
    fn private_message_plugin(block: bool) -> crate::plugin::PluginHost {
        let body = if block {
            "(i32.const 1)".to_owned()
        } else {
            "(call $set_text (i32.const 0) (i32.const 4)) (i32.const 0)".to_owned()
        };
        let wat_src = format!(
            r#"(module
              (import "ferrix" "set_text" (func $set_text (param i32 i32)))
              (memory (export "memory") 1)
              (data (i32.const 0) "[dm]")
              (global $next (mut i32) (i32.const 4096))
              (func (export "alloc") (param $size i32) (result i32)
                (local $p i32)
                (local.set $p (global.get $next))
                (global.set $next (i32.add (global.get $next) (local.get $size)))
                (local.get $p))
              (func (export "ferrix_on_private_message") (param i32 i32) (result i32)
                {body}))"#
        );
        let mut host = crate::plugin::PluginHost::new(crate::plugin::DEFAULT_FUEL);
        host.load_bytes("dm", &wat::parse_str(&wat_src).expect("parses"))
            .expect("loads");
        host.set_expose_private_messages(true);
        host
    }

    #[test]
    fn relayed_private_messages_pass_the_private_message_policy() {
        for block in [false, true] {
            let server = test_server();
            server.attach_plugins(private_message_plugin(block));
            assert!(server.route_authorize("2BB", "2BB"));
            assert!(
                server
                    .accept_remote_user(remote("2BB", "2BBalice", "alice"))
                    .is_none()
            );
            let (_bob, mut bob_rx) = local_client(&server, 1, "bob");
            let source = "alice!u@h";
            // A single relayed DM.
            server.deliver_remote_message(
                source,
                "bob",
                false,
                Some("M1".to_owned()),
                Some(1),
                None,
                "single secret",
            );
            // A multiline one, as one message.
            server.remote_batch_open(
                "2BB",
                "B1".to_owned(),
                source.to_owned(),
                "bob".to_owned(),
                false,
                2,
                None,
            );
            assert!(server.remote_batch_line("2BB", source, "bob", false, Some("B1"), "batch one"));
            assert!(server.remote_batch_line(
                "2BB",
                source,
                "bob",
                false,
                Some("B1/1"),
                "batch two"
            ));
            server.remote_batch_close("2BB", "B1", source, "bob");
            let seen = drain_mailbox(&mut bob_rx);
            assert!(
                !seen.contains("secret") && !seen.contains("batch"),
                "{seen}"
            );
            let stored: Vec<String> = server
                .history
                .latest(
                    &server.dm_key("alice", "bob"),
                    &crate::history::Selector::Latest,
                    10,
                    false,
                )
                .iter()
                .map(|m| m.text.clone())
                .collect();
            if block {
                assert!(!seen.contains("PRIVMSG"), "{seen}");
                assert!(stored.is_empty(), "{stored:?}");
            } else {
                assert_eq!(seen.matches("PRIVMSG bob :[dm]").count(), 3, "{seen}");
                assert_eq!(stored, ["[dm]", "[dm]\n[dm]"]);
            }
        }
    }

    #[test]
    fn a_private_batch_is_relayed_to_its_recipient_under_the_nick_it_has_then() {
        let server = test_server();
        let (link_b, mut rx_b) = link_handle("2BB", "irc.b");
        let (link_c, mut rx_c) = link_handle("3CC", "irc.c");
        server.register_link(link_b);
        server.register_link(link_c);
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(server.route_authorize("3CC", "3CC"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBbob", "bob"))
                .is_none()
        );
        let (alice, _alice_rx) = local_client(&server, 1, "alice");
        let mut session = crate::session::Session::new(
            server.clone(),
            alice,
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
        );
        let source = "alice!alice@h";
        // A first line that fills a piece addressed to `bob`, so it cuts
        // into two addressed to `robert`.
        let first = "x".repeat(crate::history::line_text_max(source.len(), "PRIVMSG", 3));
        let text = format!("{first}\ntwo");
        let send = crate::session::MultilineSend {
            reference: "r".to_owned(),
            msgid: "B1".to_owned(),
            time_ms: 1,
            msgid_pending: false,
            client_tags: None,
            pushed: std::collections::HashSet::new(),
            concat: false,
            relay: Some(crate::session::BatchRelay {
                source: source.to_owned(),
                target: "bob".to_owned(),
                dm_uid: Some("2BBbob".to_owned()),
                dm_sid: None,
                text: text.clone(),
                started: true,
            }),
            channel_push: None,
            recipient: None,
            channel: None,
        };
        let pending = crate::session::PendingHistory {
            folded: server.dm_key("alice", "bob"),
            destination: crate::session::HistoryDestination::Private,
            message: crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: "B1".to_owned(),
                time_ms: 1,
                source: source.to_owned(),
                account: None,
                kind: crate::history::MessageKind::PrivMsg,
                target: "bob".to_owned(),
                text,
            },
        };
        session.multiline_send = Some(send.clone());
        session.multiline_history = Some(pending.clone());
        // Between its lines and their commit: bob is renamed, and another
        // user, on another server, takes the nick.
        let _ = server.remote_nick_change("2BBbob", "robert");
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCbob", "bob"))
                .is_none()
        );
        session.resolve_dm_relay();
        // The record names the recipient as the relay does.
        let record = session
            .multiline_history
            .as_ref()
            .map(|p| p.message.clone())
            .expect("kept");
        assert_eq!(record.target, "robert");
        session.relay_batch("bob", &send, false);
        let mut to_b = String::new();
        while let Ok(line) = rx_b.try_recv() {
            to_b.push_str(&String::from_utf8_lossy(&line));
        }
        assert!(rx_c.try_recv().is_err(), "the new bob's server got it");
        assert!(to_b.contains("SMULTI +B1 alice!alice@h robert "), "{to_b}");
        assert!(to_b.contains("SMULTI -B1 alice!alice@h robert"), "{to_b}");
        assert!(!to_b.contains(" bob "), "{to_b}");
        // Its line msgids are the ones the record cuts into (what a REDACT
        // names after a restart).
        let relayed: Vec<&str> = to_b
            .split("\r\n")
            .filter(|l| l.starts_with("SMSG alice!alice@h robert "))
            .filter_map(|l| l.split(' ').nth(4))
            .collect();
        let stored: Vec<String> = crate::history::message_pieces(&record)
            .iter()
            .enumerate()
            .map(|(i, (_, concat))| crate::s2s::batch_line_msgid("B1", i, *concat))
            .collect();
        assert_eq!(relayed.len(), 3, "{to_b}");
        assert_eq!(relayed, stored);
        // A recipient gone meanwhile gets nothing, and nobody in its place.
        session.multiline_send = Some(send.clone());
        session.multiline_history = Some(pending);
        server.remote_quit("2BBbob", "bye");
        let _ = server.remote_nick_change("3CCbob", "robert");
        session.resolve_dm_relay();
        session.relay_batch("bob", &send, false);
        assert!(rx_b.try_recv().is_err());
        assert!(rx_c.try_recv().is_err());
    }

    #[test]
    fn a_batch_end_in_time_is_not_timed_out_by_the_wait_for_link_room() {
        let server = test_server();
        let (alice, mut alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);
        let mut session = crate::session::Session::new(
            server.clone(),
            alice,
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
        );
        session.registered = true;
        let opened = std::time::Instant::now()
            .checked_sub(
                crate::session::CLIENT_BATCH_TIMEOUT - std::time::Duration::from_millis(100),
            )
            .expect("clock");
        let batch = |opened| crate::session::MultilineBatch {
            reference: "m".to_owned(),
            target: "#g".to_owned(),
            is_notice: false,
            lines: vec![("in time".to_owned(), false)],
            bytes: 7,
            failed: false,
            label: None,
            client_tags: None,
            opened,
            closed_at: None,
            bound: None,
            bot: None,
        };
        session.multiline = Some(batch(opened));
        let end = ferrix_protocol::Message::parse(b"BATCH -m").expect("parses");
        // Its end arrives in time; the wait for room (none here) takes the
        // batch past the timeout before the command runs.
        let _ = session.multiline_end_room(&end);
        std::thread::sleep(std::time::Duration::from_millis(200));
        crate::command::dispatch(&mut session, &end);
        let seen = drain_mailbox(&mut alice_rx);
        assert!(!seen.contains("TIMEOUT"), "{seen}");
        let stored = server
            .history
            .latest("#g", &crate::history::Selector::Latest, 10, false);
        assert_eq!(stored.len(), 1);
        // An end that arrives too late still times out.
        let late = opened
            .checked_sub(std::time::Duration::from_secs(1))
            .expect("clock");
        session.multiline = Some(batch(late));
        let _ = session.multiline_end_room(&end);
        crate::command::dispatch(&mut session, &end);
        assert!(drain_mailbox(&mut alice_rx).contains("FAIL BATCH TIMEOUT"));
    }

    #[test]
    fn a_local_batch_end_makes_room_for_what_plugins_may_grow_it_to() {
        let server = test_server();
        let (link, _rx) = link_handle("2BB", "irc.b");
        server.register_link(link);
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBbob", "bob"))
                .is_none()
        );
        let (alice, _alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);
        server.remote_join("#g", "2BBbob", MemberPrefix::default(), 0);
        let mut session = crate::session::Session::new(
            server.clone(),
            alice,
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
        );
        // Short lines, each of which a plugin may make its longest text.
        let lines = crate::cap::MULTILINE_MAX_LINES;
        session.multiline = Some(crate::session::MultilineBatch {
            reference: "m".to_owned(),
            target: "#g".to_owned(),
            is_notice: false,
            lines: vec![("x".to_owned(), false); lines],
            bytes: lines * 2,
            failed: false,
            label: None,
            client_tags: None,
            opened: std::time::Instant::now(),
            closed_at: None,
            bound: None,
            bot: None,
        });
        let end = ferrix_protocol::Message::parse(b"BATCH -m").expect("parses");
        let grown = vec!["é".repeat(crate::plugin::MAX_TEXT_BYTES / 2); lines].join("\n");
        let most = crate::history::text_pieces(&grown, 0).len() + 2;
        let (_, room) = session.multiline_end_room(&end).expect("goes to irc.b");
        assert!(room < most, "without plugins: {room}");
        server.attach_plugins(private_message_plugin(false));
        let (_, room) = session.multiline_end_room(&end).expect("goes to irc.b");
        assert!(room >= most, "{room} < {most}");
    }

    #[test]
    fn a_local_batch_end_waits_for_room_on_the_links_it_goes_out_on() {
        let server = test_server();
        let (link, _rx) = link_handle("2BB", "irc.b");
        server.register_link(link);
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBbob", "bob"))
                .is_none()
        );
        let (alice, _alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);
        server.remote_join("#g", "2BBbob", MemberPrefix::default(), 0);
        let mut session = crate::session::Session::new(
            server.clone(),
            alice,
            std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
            None,
        );
        // The longest lines the batch may hold, for the longest source and
        // target: every piece and both frames are counted.
        let text = "x".repeat(400);
        let lines = crate::cap::MULTILINE_MAX_BYTES / (text.len() + 1);
        session.multiline = Some(crate::session::MultilineBatch {
            reference: "m".to_owned(),
            target: "#g".to_owned(),
            is_notice: false,
            lines: vec![(text.clone(), false); lines],
            bytes: lines * (text.len() + 1),
            failed: false,
            label: None,
            client_tags: None,
            opened: std::time::Instant::now(),
            closed_at: None,
            bound: None,
            bot: None,
        });
        let end = ferrix_protocol::Message::parse(b"BATCH -m").expect("parses");
        let (links, room) = session.multiline_end_room(&end).expect("goes to irc.b");
        assert_eq!(links, ["2BB"]);
        let whole = vec![text.as_str(); lines].join("\n");
        let pieces = crate::history::text_pieces(&whole, 0).len();
        assert!(room >= pieces + 2, "{room} < {pieces} + 2");
        // Another batch's end, or one to a local user only, waits for none.
        let other = ferrix_protocol::Message::parse(b"BATCH -x").expect("parses");
        assert!(session.multiline_end_room(&other).is_none());
        if let Some(batch) = session.multiline.as_mut() {
            batch.target = "alice".to_owned();
        }
        assert!(session.multiline_end_room(&end).is_none());
    }

    #[test]
    fn remote_topic_mode_kick_are_applied_and_announced() {
        let server = test_server(); // our SID is "1AA"
        let (alice, mut alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);

        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBbob", "bob"))
                .is_none()
        );
        server.remote_join("#g", "2BBbob", MemberPrefix::default(), 0);
        let _ = drain_mailbox(&mut alice_rx);

        // Topic: applied and announced with the remote user's mask.
        server.remote_topic("#g", "2BBbob", "bob", 99, "hello from afar");
        let seen = drain_mailbox(&mut alice_rx);
        assert!(
            seen.contains("bob!u@h TOPIC #g :hello from afar"),
            "topic not announced: {seen:?}"
        );
        let channel = server.find_channel("#g").unwrap();
        assert_eq!(
            channel.data.lock().topic.as_ref().unwrap().text,
            "hello from afar"
        );

        // Mode: `+m` plus an op for a LOCAL member addressed by its UID.
        server.remote_mode("#g", "2BBbob", 0, "+mo", &["1AA1".to_owned()]);
        let seen = drain_mailbox(&mut alice_rx);
        assert!(
            seen.contains("MODE #g +mo alice"),
            "mode not announced with the nick: {seen:?}"
        );
        {
            let d = channel.data.lock();
            assert!(d.modes.moderated);
            assert!(d.members.get(&alice.id).unwrap().prefix.op);
        }

        // Kick of the local member: announced (the target sees it) and applied.
        server.remote_kick("#g", "2BBbob", "1AA1", "begone");
        let seen = drain_mailbox(&mut alice_rx);
        assert!(
            seen.contains("KICK #g alice :begone"),
            "kick not announced: {seen:?}"
        );
        assert!(!channel.data.lock().has_member(alice.id));
        assert!(!alice.data.lock().channels.contains("#g"));
    }

    fn caps_of(caps: &[crate::cap::Cap]) -> crate::cap::CapSet {
        crate::cap::CapSet::from_bits(caps.iter().fold(0, |bits, c| bits | c.bit()))
    }

    #[test]
    fn netsplit_quits_travel_in_one_netsplit_batch() {
        use crate::cap::Cap;
        let server = test_server();
        let (alice, mut alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);
        let (_carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#g", false);
        alice.set_caps(caps_of(&[Cap::Batch, Cap::ServerTime]));
        let (b, _b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("link registers");
        assert!(server.route_authorize("2BB", "2BB"));
        for (uid, nick) in [("2BBbob", "bob"), ("2BBdan", "dan")] {
            assert!(
                server
                    .accept_remote_user(remote("2BB", uid, nick))
                    .is_none()
            );
            server.remote_join("#g", uid, MemberPrefix::default(), 0);
        }
        let _ = (drain_mailbox(&mut alice_rx), drain_mailbox(&mut carol_rx));

        server.drop_link("2BB");
        let seen = drain_mailbox(&mut alice_rx);
        let lines: Vec<&str> = seen.lines().collect();
        assert_eq!(lines.len(), 4, "{seen}");
        let open = lines[0];
        assert!(
            open.contains(" BATCH +") && open.ends_with("netsplit *.net *.split"),
            "{seen}"
        );
        let reference = open.split('+').nth(1).unwrap().split(' ').next().unwrap();
        for quit in &lines[1..3] {
            assert!(
                quit.starts_with(&format!("@batch={reference};time=")),
                "{seen}"
            );
            assert!(quit.contains(" QUIT :*.net *.split"), "{seen}");
        }
        assert!(lines[3].ends_with(&format!("BATCH -{reference}")), "{seen}");
        // Without `batch` the QUITs come plain.
        let plain = drain_mailbox(&mut carol_rx);
        assert!(!plain.contains("BATCH"), "{plain}");
        assert_eq!(plain.matches(" QUIT ").count(), 2, "{plain}");
    }

    #[test]
    fn burst_joins_travel_in_one_netjoin_batch_until_end_of_burst() {
        use crate::cap::Cap;
        let server = test_server();
        let (alice, mut alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);
        alice.set_caps(caps_of(&[Cap::Batch]));
        let (b, _b_rx) = link_handle("2BB", "irc.b");
        server.try_register_link(b).expect("link registers");
        assert!(server.route_authorize("2BB", "2BB"));
        server.begin_netjoin("2BB");
        for (uid, nick) in [("2BBbob", "bob"), ("2BBdan", "dan")] {
            assert!(
                server
                    .accept_remote_user(remote("2BB", uid, nick))
                    .is_none()
            );
            server.remote_join("#g", uid, MemberPrefix::default(), 0);
        }
        server.end_netjoin("2BB");
        let seen = drain_mailbox(&mut alice_rx);
        let lines: Vec<&str> = seen.lines().collect();
        assert_eq!(lines.len(), 4, "{seen}");
        assert!(lines[0].ends_with("netjoin *.net *.join"), "{seen}");
        let reference = lines[0]
            .split('+')
            .nth(1)
            .unwrap()
            .split(' ')
            .next()
            .unwrap();
        assert!(
            lines[1].starts_with(&format!("@batch={reference} :bob!u@h JOIN #g")),
            "{seen}"
        );
        assert!(
            lines[2].starts_with(&format!("@batch={reference} :dan!u@h JOIN #g")),
            "{seen}"
        );
        assert!(lines[3].ends_with(&format!("BATCH -{reference}")), "{seen}");

        // After the burst, JOINs are plain again.
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBeve", "eve"))
                .is_none()
        );
        server.remote_join("#g", "2BBeve", MemberPrefix::default(), 0);
        let later = drain_mailbox(&mut alice_rx);
        assert!(!later.contains("batch"), "{later}");
        // The safety net does nothing once the batch is closed.
        server.end_netjoin_ref("2BB", reference);
        assert!(drain_mailbox(&mut alice_rx).is_empty());
    }

    #[test]
    fn a_channel_registered_under_an_invisible_name_stays_reachable() {
        let server = test_server();
        let old = "#help\u{200B}";
        assert!(!server.is_channel(old));
        assert!(server.register_channel(&server.fold(old), "founder"));
        assert!(server.is_channel(old));
        assert!(!server.is_channel("#new\u{200B}"));
    }

    #[test]
    fn long_text_is_split_between_characters() {
        let text = "é".repeat(300);
        let parts = split_utf8(&text, 101);
        assert!(parts.iter().all(|p| p.len() <= 101));
        assert_eq!(parts.concat(), text);
        assert_eq!(split_utf8("short", 10), ["short"]);
    }

    #[test]
    fn the_origin_names_the_lines_of_its_batch_redacted_elsewhere() {
        let server = test_server();
        server.history.set_msgid_prefix("1AA");
        let (link, mut rx) = link_handle("2BB", "irc.b");
        server.register_link(link);
        let stored = |msgid: &str| {
            Arc::new(crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: msgid.to_owned(),
                time_ms: 1,
                source: "n!u@h".to_owned(),
                account: None,
                kind: crate::history::MessageKind::PrivMsg,
                target: "#a".to_owned(),
                text: "one\ntwo\nthree".to_owned(),
            })
        };
        // Its own batch, stored (after a restart: nothing remembered), and
        // one from another server.
        server.history.record("#a", stored("1AA-5"));
        server.history.record("#a", stored("2BB-9"));
        server.remote_redact("2BBaaa", "#a", "1AA-5", "gone", None);
        let sent: Vec<String> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|line| String::from_utf8_lossy(&line).trim_end().to_owned())
            .collect();
        let ids: Vec<&str> = sent.iter().filter_map(|l| l.split(' ').nth(3)).collect();
        assert_eq!(ids, ["1AA-5/1", "1AA-5/2"], "{sent:?}");
        // From the server itself: every server takes it, from either side.
        assert!(sent.iter().all(|l| l.contains("SREDACT * #a ")), "{sent:?}");
        // Once: the message is gone now.
        server.remote_redact("2BBaaa", "#a", "1AA-5", "gone", None);
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 0);
        // Another server's batch is that server's to name.
        server.remote_redact("2BBaaa", "#a", "2BB-9", "gone", None);
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 0);
    }

    #[test]
    fn the_origin_names_remembered_lines_only_in_the_batch_s_channel() {
        let server = test_server();
        server.history.set_msgid_prefix("1AA");
        let (link, mut rx) = link_handle("2BB", "irc.b");
        server.register_link(link);
        server.get_or_create_channel("#a", "#a");
        server.get_or_create_channel("#b", "#b");
        // Relayed to #a (a plugin rewrote its lines): no record here, it
        // left the history, yet the lines are remembered.
        for line in ["1AA-5/1c", "1AA-5/2"] {
            server.note_relayed_line("1AA-5", line, "#a");
        }
        // A REDACT naming it in another channel names none of them.
        server.remote_redact("2BBaaa", "#b", "1AA-5", "", None);
        assert!(sredact_ids(&mut rx).is_empty());
        // In its own channel, under its new name too, it names them.
        assert!(server.rename_channel("#a", "#c").is_ok());
        server.remote_redact("2BBaaa", "#c", "1AA-5", "", None);
        assert_eq!(sredact_ids(&mut rx), ["1AA-5/1c", "1AA-5/2"]);
    }

    #[test]
    fn redacting_a_relayed_multiline_message_names_its_lines_too() {
        let server = test_server();
        let (link, mut rx) = link_handle("2BB", "irc.b");
        server.register_link(link);
        // The first line is the batch msgid itself, named anyway.
        for line in ["B", "B/1c", "B/2"] {
            server.note_relayed_line("B", line, "#a");
        }
        server.note_relayed_line("C", "C/1", "#a");
        server.propagate_redact(7, "#a", "B", "oops", &[], None);
        let mut sent = Vec::new();
        while let Ok(line) = rx.try_recv() {
            sent.push(String::from_utf8_lossy(&line).trim_end().to_owned());
        }
        let ids: Vec<&str> = sent.iter().filter_map(|l| l.split(' ').nth(3)).collect();
        assert_eq!(ids, ["B", "B/1c", "B/2"], "{sent:?}");
        assert!(sent.iter().all(|l| l.contains("SREDACT")), "{sent:?}");
        // Named once: a second REDACT of the batch sends only its msgid.
        server.propagate_redact(7, "#a", "B", "oops", &[], None);
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 1);
        // A plain message has no lines to name.
        server.propagate_redact(7, "#a", "X", "", &[], None);
        assert_eq!(std::iter::from_fn(|| rx.try_recv().ok()).count(), 1);
    }

    fn sredact_ids(rx: &mut mpsc::Receiver<Bytes>) -> Vec<String> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|line| String::from_utf8_lossy(&line).trim_end().to_owned())
            .filter(|line| line.contains("SREDACT"))
            .filter_map(|line| line.split(' ').nth(3).map(str::to_owned))
            .collect()
    }

    #[test]
    fn an_unremembered_multiline_redaction_names_its_lines_from_the_record() {
        // After a restart, or once the batch left the bounded memory: the
        // line msgids follow from the stored message.
        let server = test_server();
        let (link, mut rx) = link_handle("2BB", "irc.b");
        server.register_link(link);
        let stored = crate::history::StoredMessage {
            withheld_from: None,
            tags: None,
            bot: false,
            msgid: "B".to_owned(),
            time_ms: 1,
            source: "n!u@h".to_owned(),
            account: None,
            kind: crate::history::MessageKind::PrivMsg,
            target: "#a".to_owned(),
            text: "one\n\nthree".to_owned(),
        };
        server.propagate_redact(7, "#a", "B", "", &[Arc::new(stored.clone())], None);
        assert_eq!(sredact_ids(&mut rx), ["B", "B/1", "B/2"]);
        // A single-line message names only itself.
        let single = crate::history::StoredMessage {
            withheld_from: None,
            tags: None,
            bot: false,
            text: "one".to_owned(),
            ..stored.clone()
        };
        server.propagate_redact(7, "#a", "B", "", &[Arc::new(single.clone())], None);
        assert_eq!(sredact_ids(&mut rx), ["B"]);
        // A batch stored line by line here (it came through a server older
        // than 1.9.1): every line removed is named.
        let line = |id: &str| {
            Arc::new(crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: id.to_owned(),
                ..single.clone()
            })
        };
        server.propagate_redact(
            7,
            "#a",
            "B",
            "",
            &[line("B"), line("B/1"), line("B/2c")],
            None,
        );
        assert_eq!(sredact_ids(&mut rx), ["B", "B/1", "B/2c"]);
    }

    #[test]
    fn a_server_that_received_a_batch_names_its_lines_when_redacting() {
        // An operator on a 1.9.1 server that only received the batch: its
        // REDACT names the line msgids too, as the origin's would.
        let server = test_server();
        let (link, mut rx) = link_handle("2BB", "irc.b");
        server.register_link(link);
        server.remote_batch_open(
            "2BB",
            "B".to_owned(),
            "2BBaaa".to_owned(),
            "#a".to_owned(),
            false,
            1,
            None,
        );
        // The first line carries the batch msgid itself.
        for (line, text) in [("B", "one"), ("B/1c", " more"), ("B/2", "two")] {
            assert!(server.remote_batch_line("2BB", "2BBaaa", "#a", false, Some(line), text));
        }
        // A line for another destination, or a notice, is not the batch's.
        assert!(!server.remote_batch_line("2BB", "2BBaaa", "#b", false, Some("B/3"), "x"));
        assert!(!server.remote_batch_line("2BB", "2BBaaa", "#a", true, Some("B/3"), "x"));
        // Nor does a close for another destination end it.
        server.remote_batch_close("2BB", "B", "2BBaaa", "#b");
        assert!(server.remote_batch_line("2BB", "2BBaaa", "#A", false, Some("B/3"), "four"));
        server.remote_batch_close("2BB", "B", "2BBaaa", "#a");
        let _ = sredact_ids(&mut rx);
        server.propagate_redact(7, "#a", "B", "", &[], None);
        assert_eq!(sredact_ids(&mut rx), ["B", "B/1c", "B/2", "B/3"]);
    }

    #[test]
    fn a_batch_fits_a_receiver_within_the_limits_it_holds_a_peer_to() {
        let short = vec!["x"; MAX_REMOTE_BATCH_LINES];
        assert!(fits_remote_batch(short.iter().copied()));
        let more = vec!["x"; MAX_REMOTE_BATCH_LINES + 1];
        assert!(!fits_remote_batch(more.iter().copied()));
        // A plugin's 400-byte rewrite of 21 one-byte lines is too big.
        let long = "y".repeat(400);
        assert!(!fits_remote_batch(std::iter::repeat_n(long.as_str(), 21)));
        assert!(fits_remote_batch(std::iter::repeat_n(long.as_str(), 20)));
    }

    #[test]
    fn a_hop_passes_on_lines_its_plugin_grew_past_the_limits_without_smulti() {
        let message = RemoteMultiline {
            msgid: "B",
            source: "alice!a@h",
            target: "#c",
            notice: false,
            time_ms: 1,
            tags: None,
            account: None,
            sender: None,
            bot: false,
            oper: false,
        };
        let ids: Vec<String> = (0..21)
            .map(|i| crate::s2s::batch_line_msgid("B", i, false))
            .collect();
        let starts = |frames: &[Bytes]| {
            frames
                .iter()
                .filter(|f| String::from_utf8_lossy(f).contains("SMULTI"))
                .count()
        };
        let short = vec![("x".to_owned(), false); 21];
        let frames = message.frames(&short, &ids, true);
        assert_eq!((frames.len(), starts(&frames)), (23, 2));
        let grown = vec![("y".repeat(400), false); 21];
        let frames = message.frames(&grown, &ids, true);
        assert_eq!((frames.len(), starts(&frames)), (21, 0));
        // Each line keeps the msgid it came with.
        for (frame, id) in frames.iter().zip(&ids) {
            assert!(String::from_utf8_lossy(frame).contains(&format!(" {id} ")));
        }
    }

    #[test]
    fn a_collected_batch_follows_its_renamed_destination() {
        let server = test_server();
        let open = |msgid: &str, target: &str| {
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "2BBaaa".to_owned(),
                target.to_owned(),
                false,
                1,
                None,
            );
        };
        open("B", "#Old");
        open("S", "@#old");
        open("D", "Bob");
        assert!(server.remote_batch_line("2BB", "2BBaaa", "#old", false, Some("B"), "one"));
        assert_eq!(server.remote_batch_frames("B"), 3);
        assert_eq!(server.next_expired_remote_batch("2BB"), None);
        server.retarget_remote_batches("#old", "#new");
        server.retarget_remote_batches("bob", "robert");
        // Lines and the end may name the new destination, or still the old
        // one (sent before the peer learned of the rename).
        assert!(server.remote_batch_line("2BB", "2BBaaa", "#old", false, Some("B/1"), "x"));
        assert!(!server.remote_batch_line("2BB", "2BBaaa", "#other", false, Some("B/2"), "y"));
        assert!(server.remote_batch_line("2BB", "2BBaaa", "#NEW", false, Some("B/2"), "two"));
        assert!(server.remote_batch_line("2BB", "2BBaaa", "@#new", false, Some("S"), "ops"));
        assert!(server.remote_batch_line("2BB", "2BBaaa", "robert", false, Some("D"), "hi"));
        assert!(server.remote_batch_line("2BB", "2BBaaa", "Bob", false, Some("D/1"), "there"));
        server.remote_batch_close("2BB", "B", "2BBaaa", "#other");
        assert_eq!(server.remote_batch_frames("B"), 5);
        server.remote_batch_close("2BB", "B", "2BBaaa", "#old");
        assert_eq!(server.remote_batch_frames("B"), 0);
        server.remote_batch_close("2BB", "D", "2BBaaa", "bob");
        assert_eq!(server.remote_batch_frames("D"), 0);
    }

    #[test]
    fn a_batch_redacted_while_collected_is_neither_delivered_nor_stored() {
        let server = test_server();
        let (_channel, _created, _guard) = server.begin_join("#a", "#a");
        for (msgid, redact) in [("K", false), ("R", true)] {
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "n!u@h".to_owned(),
                "#a".to_owned(),
                false,
                1,
                None,
            );
            assert!(server.remote_batch_line("2BB", "n!u@h", "#a", false, Some(msgid), "one"));
            if redact {
                server.remote_redact("2BBaaa", "#A", msgid, "", None);
            }
            // Its other lines are still taken in, not shown on their own.
            let line = format!("{msgid}/1");
            assert!(server.remote_batch_line("2BB", "n!u@h", "#a", false, Some(&line), "two"));
            server.remote_batch_close("2BB", msgid, "n!u@h", "#a");
        }
        let stored: Vec<String> = server
            .history
            .latest("#a", &crate::history::Selector::Latest, 10, true)
            .iter()
            .map(|m| m.msgid.clone())
            .collect();
        assert_eq!(stored, ["K"]);
    }

    /// A channel that went while a peer's batch for it was collected, and
    /// was created anew under its name, is another channel: the batch is
    /// neither shown there nor stored in its history, whether or not
    /// something still holds the old entry. A registered channel's name
    /// keeps its messages across such a gap.
    #[test]
    fn a_batch_for_a_channel_that_went_meanwhile_skips_its_successor() {
        let server = Arc::new(test_server());
        assert!(server.register_channel("#kept", "founder"));
        for (name, delivered) in [("#gone", false), ("#kept", true)] {
            for hold in [false, true] {
                let (first, created, joining) = server.begin_join(name, name);
                assert!(created);
                server.remote_batch_open(
                    "2BB",
                    "B".to_owned(),
                    "n!u@h".to_owned(),
                    name.to_owned(),
                    false,
                    1,
                    None,
                );
                assert!(server.remote_batch_line("2BB", "n!u@h", name, false, Some("B"), "one"));
                // Nobody stays in it: it goes, and someone creates it again.
                drop(joining);
                server.reap_channel(name);
                assert!(server.find_channel(name).is_none());
                let held = hold.then_some(first);
                let (channel, created, _guard) = server.begin_join(name, name);
                assert!(created);
                let (bob, mut rx) = local_client(&server, 7, "bob");
                channel.data.lock().members.insert(
                    bob.id,
                    Member {
                        entry: bob.clone(),
                        prefix: MemberPrefix {
                            op: false,
                            voice: false,
                        },
                    },
                );
                server.remote_batch_close("2BB", "B", "n!u@h", name);
                let stored = server
                    .history
                    .latest(name, &crate::history::Selector::Latest, 10, true)
                    .len();
                assert_eq!(stored, usize::from(delivered), "{name} held: {hold}");
                let shown = drain_mailbox(&mut rx).contains("one");
                assert_eq!(shown, delivered, "{name} held: {hold}");
                server.history.redact_all(name, "B");
                server.channels.remove(name);
                drop(held);
            }
        }
    }

    /// A registered channel keeps its messages across an empty period only
    /// under the same registration: one registered anew under its name
    /// meanwhile is another channel.
    #[test]
    fn a_batch_for_a_registered_channel_skips_a_registration_made_since() {
        let server = Arc::new(test_server());
        for (name, again) in [("#again", true), ("#kept", false)] {
            assert!(server.register_channel(name, "founder"));
            let (_first, created, joining) = server.begin_join(name, name);
            assert!(created);
            server.remote_batch_open(
                "2BB",
                "B".to_owned(),
                "n!u@h".to_owned(),
                name.to_owned(),
                false,
                1,
                None,
            );
            assert!(server.remote_batch_line("2BB", "n!u@h", name, false, Some("B"), "one"));
            drop(joining);
            server.reap_channel(name);
            if again {
                server.drop_channel_registration(name);
                assert!(server.register_channel(name, "other"));
            }
            let (channel, _, _guard) = server.begin_join(name, name);
            let (bob, mut rx) = local_client(&server, 7, "bob");
            channel.data.lock().members.insert(
                bob.id,
                Member {
                    entry: bob.clone(),
                    prefix: MemberPrefix::default(),
                },
            );
            server.remote_batch_close("2BB", "B", "n!u@h", name);
            assert_eq!(drain_mailbox(&mut rx).contains("one"), !again, "{name}");
            assert_eq!(server.history.find(name, "B").is_some(), !again, "{name}");
            server.release_nick("bob");
        }
    }

    /// Renames while a peer's batch for a channel's name opens: one moves
    /// away, another takes the name and is registered, moves away too, and
    /// the first comes back. The batch is bound to a channel with its own
    /// registration, and the other, back under the name once the first is
    /// gone, does not get it.
    #[test]
    fn a_peer_s_batch_binds_a_channel_with_its_own_registration() {
        let server = Arc::new(test_server());
        let (first, created, joining) = server.begin_join("#a", "#a");
        assert!(created);
        let kept = Arc::new(Mutex::new(Vec::new()));
        let renaming = Arc::new(Mutex::new(None));
        {
            let hook = server.open_hook.clone();
            let (server, kept, renaming) = (server.clone(), kept.clone(), renaming.clone());
            let (mut found, mut read) = (true, true);
            let (go, went) = std::sync::mpsc::channel::<()>();
            let (done, finished) = std::sync::mpsc::channel::<()>();
            let mut went = Some(went);
            *hook.0.lock() = Some(Box::new(move |point| {
                // Let the renames run, if they can: the first two after the
                // channel is found, the others after its registration is
                // read.
                let wait = |finished: &std::sync::mpsc::Receiver<()>| {
                    let _ = finished.recv_timeout(std::time::Duration::from_millis(300));
                };
                if point == "found" && std::mem::take(&mut found) {
                    let (server, kept, done) = (server.clone(), kept.clone(), done.clone());
                    let went = went.take().expect("once");
                    *renaming.lock() = Some(std::thread::spawn(move || {
                        assert!(server.rename_channel("#a", "#m").is_ok());
                        kept.lock().push(server.begin_join("#a", "#a"));
                        assert!(server.register_channel("#a", "founder"));
                        let _ = done.send(());
                        went.recv().expect("go");
                        assert!(server.rename_channel("#a", "#n").is_ok());
                        assert!(server.rename_channel("#m", "#a").is_ok());
                        let _ = done.send(());
                    }));
                    wait(&finished);
                } else if point == "registration" && std::mem::take(&mut read) {
                    go.send(()).expect("go");
                    wait(&finished);
                }
            }));
        }
        server.remote_batch_open(
            "2BB",
            "B".to_owned(),
            "n!u@h".to_owned(),
            "#a".to_owned(),
            false,
            1,
            None,
        );
        *server.open_hook.0.lock() = None;
        renaming
            .lock()
            .take()
            .expect("renamed")
            .join()
            .expect("renames");
        assert!(server.remote_batch_line("2BB", "n!u@h", "#a", false, Some("B"), "one"));
        {
            let open = server.remote_batches.lock();
            let batch = open.get("B").expect("open");
            let bound = batch
                .channel
                .as_ref()
                .and_then(Weak::upgrade)
                .expect("bound");
            let name = server.fold(&bound.data.lock().name);
            assert_eq!(batch.registration, server.registration_id(&name), "{name}");
        }
        // The first goes; the other comes back under the name, with bob.
        drop(first);
        drop(joining);
        server.reap_channel("#a");
        assert!(server.find_channel("#a").is_none());
        assert!(server.rename_channel("#n", "#a").is_ok());
        let other = server.find_channel("#a").expect("back");
        let (bob, mut rx) = local_client(&server, 7, "bob");
        other.data.lock().members.insert(
            bob.id,
            Member {
                entry: bob.clone(),
                prefix: MemberPrefix::default(),
            },
        );
        server.remote_batch_close("2BB", "B", "n!u@h", "#a");
        assert!(!drain_mailbox(&mut rx).contains("one"));
        assert!(server.history.find("#a", "B").is_none());
    }

    /// Relay the multiline message `msgid` of `lines` from `n!u@h` on peer
    /// `2BB` to `target`, start to end.
    fn relay_batch_from_peer(server: &Server, msgid: &str, target: &str, lines: &[&str]) {
        server.remote_batch_open(
            "2BB",
            msgid.to_owned(),
            "n!u@h".to_owned(),
            target.to_owned(),
            false,
            1,
            None,
        );
        for (index, text) in lines.iter().enumerate() {
            let id = crate::s2s::batch_line_msgid(msgid, index, false);
            assert!(server.remote_batch_line("2BB", "n!u@h", target, false, Some(&id), text));
        }
        server.remote_batch_close("2BB", msgid, "n!u@h", target);
    }

    /// Older servers do not know `+R`, so their guests are refused here, and
    /// told. Everybody else gets through, and all of it once the mode is off.
    #[test]
    fn a_guest_whom_their_server_did_not_refuse_is_refused_here() {
        let server = test_server();
        let (link, mut sent) = link_handle("2BB", "irc.b");
        server.register_link(link);
        assert!(server.route_authorize("2BB", "2BB"));
        for (nick, umodes, account) in [
            ("n", "+iB", None),
            ("oper", "+o", None),
            ("helper", "+BS", None),
            ("zoe", "+i", Some("zoe")),
        ] {
            let mut user = remote("2BB", &format!("2BB{nick}"), nick);
            user.account = account.map(str::to_owned);
            assert!(server.accept_remote_user(user).is_none());
            server.remote_umode(&format!("2BB{nick}"), umodes);
        }
        assert!(server.accept_remote_service("2BB", "stats", "0", "Statistics"));
        let (bob, mut got) = local_client(&server, 1, "bob");
        bob.set_caps(caps_of(&[crate::cap::Cap::MessageTags]));
        let send = |source: &str, notice: bool| {
            server.deliver_remote_message(source, "bob", notice, None, None, None, "hi");
        };
        let mut answers = || {
            let mut out = String::new();
            while let Ok(line) = sent.try_recv() {
                out.push_str(&String::from_utf8_lossy(&line));
            }
            out
        };
        bob.data.lock().only_accounts = true;
        let why = "Your message to bob was not delivered: they take private messages only from people with an account";
        // (Whoever has left meanwhile is nobody we know.)
        for source in ["n!u@h", "gone!u@h"] {
            for notice in [false, true] {
                send(source, notice);
                assert_eq!(drain_mailbox(&mut got), "", "{source}");
                let told = answers();
                assert_eq!(told.contains(why), source == "n!u@h", "{told}");
            }
        }
        relay_batch_from_peer(&server, "B", "bob", &["one", "two"]);
        let told = answers();
        assert_eq!(told.matches(why).count(), 1, "{told}");
        // (Nobody is told that nobody sees them typing.)
        server.deliver_tagmsg("2BB", "n!u@h", "bob", "+typing=active", None);
        assert_eq!(answers(), "");
        assert_eq!(drain_mailbox(&mut got), "");
        let key = server.dm_key("n", "bob");
        assert_eq!(server.history.view(&key, true).len(), 0);
        let may_call = |nick: &str| {
            crate::calls::remote_may_call(&server, &server.find_remote_user(nick).unwrap(), &bob)
        };
        assert!(!may_call("n"));
        assert!(may_call("oper") && may_call("helper") && may_call("zoe"));

        for source in ["oper!u@h", "helper!u@h", "zoe!u@h", "stats!s@h", "irc.b"] {
            for notice in [false, true] {
                send(source, notice);
                let seen = drain_mailbox(&mut got);
                assert!(seen.contains(&format!(":{source} ")), "{source}: {seen}");
            }
            assert_eq!(answers(), "", "{source}");
        }
        server.deliver_tagmsg("2BB", "zoe!u@h", "bob", "+typing=active", None);
        assert!(drain_mailbox(&mut got).contains(":zoe!u@h TAGMSG bob"));

        bob.data.lock().only_accounts = false;
        assert!(may_call("n"));
        send("n!u@h", false);
        relay_batch_from_peer(&server, "C", "bob", &["one", "two"]);
        server.deliver_tagmsg("2BB", "n!u@h", "bob", "+typing=active", None);
        let seen = drain_mailbox(&mut got);
        assert_eq!(seen.matches(":n!u@h ").count(), 4, "{seen}");
    }

    /// A multiline message is from whoever began it, whoever has the nick by
    /// its end: a guest does not get through under the nick of an account,
    /// and an account is not refused for a guest who took its nick.
    #[test]
    fn a_guest_does_not_get_through_as_who_took_their_nick_meanwhile() {
        for guest_first in [true, false] {
            let server = test_server();
            let (link, mut sent) = link_handle("2BB", "irc.b");
            server.register_link(link);
            assert!(server.route_authorize("2BB", "2BB"));
            for (nick, account) in [("n", !guest_first), ("other", guest_first)] {
                let mut user = remote("2BB", &format!("2BB{nick}"), nick);
                user.account = account.then(|| "acc".to_owned());
                assert!(server.accept_remote_user(user).is_none());
            }
            let (bob, mut got) = local_client(&server, 1, "bob");
            bob.data.lock().only_accounts = true;
            let source = "n!u@h".to_owned();
            server.remote_batch_open("2BB", "B".into(), source, "bob".into(), false, 1, None);
            for (index, text) in ["one", "two"].into_iter().enumerate() {
                let id = crate::s2s::batch_line_msgid("B", index, false);
                assert!(server.remote_batch_line("2BB", "n!u@h", "bob", false, Some(&id), text));
            }
            assert!(server.remote_nick_change("2BBn", "gone"));
            assert!(server.remote_nick_change("2BBother", "n"));
            while sent.try_recv().is_ok() {}
            server.remote_batch_close("2BB", "B", "n!u@h", "bob");
            let seen = drain_mailbox(&mut got);
            assert_eq!(seen.contains("one"), !guest_first, "{seen}");
            let mut told = String::new();
            while let Ok(line) = sent.try_recv() {
                told.push_str(&String::from_utf8_lossy(&line));
            }
            // Whoever sent it is told, not who has the nick now.
            assert_eq!(told.contains(" gone "), guest_first, "{told}");
            assert!(!told.contains(" n "), "{told}");
        }
    }

    /// A server that links later learns the modes that matter to it, `+R` and
    /// what the bots of plugins are, of our users and of those behind us.
    #[test]
    fn a_burst_says_who_wants_accounts_only_and_who_is_a_bot_of_the_server() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        let user = remote("2BB", "2BBzed", "zed");
        assert!(server.accept_remote_user(user).is_none());
        server.remote_umode("2BBzed", "+RS");
        let (bob, _rx) = local_client(&server, 1, "bob");
        bob.data.lock().only_accounts = true;
        let (warden, _rx) = local_client(&server, 2, "warden");
        warden.data.lock().of_server = true;
        let (link, _sent) = link_handle("3CC", "irc.c");
        server.register_link(link);
        let burst: Vec<String> = server
            .burst_lines("3CC")
            .iter()
            .map(|line| String::from_utf8_lossy(line).trim_end().to_owned())
            .collect();
        for (uid, modes) in [
            ("2BBzed".to_owned(), "+RS"),
            (server.local_uid(1), "+R"),
            (server.local_uid(2), "+S"),
        ] {
            let line = format!("SUMODE {uid} {modes}");
            assert!(burst.contains(&line), "{modes}: {burst:?}");
        }
        server.remote_umode("2BBzed", "-RS");
        let user = server.find_remote_user("zed").unwrap();
        assert!(!user.only_accounts && !user.of_server);
    }

    /// A server with `bob` here and `carl` behind `3CC`, both in `#a`, and
    /// two users behind `2BB`: `n` (logged in to `first`) and `other` (to
    /// `second`). `n` has begun a multiline message to `target`.
    #[allow(clippy::type_complexity)]
    fn with_a_batch_of_n(
        target: &str,
        [first, second]: [Option<&str>; 2],
    ) -> (Arc<Server>, MailboxRx, [mpsc::Receiver<Bytes>; 2]) {
        use crate::cap::Cap;
        let server = test_server();
        let (bob, got) = local_in_channel(&server, 1, "bob", "#a", false);
        bob.set_caps(caps_of(&[Cap::AccountTag, Cap::MessageTags, Cap::OperTag]));
        let links = ["2BB", "3CC"].map(|sid| {
            let (link, sent) = link_handle(sid, &format!("irc.{sid}"));
            server.try_register_link(link).expect("linked");
            assert!(server.route_authorize(sid, sid));
            sent
        });
        for (sid, nick, account) in [
            ("2BB", "n", first),
            ("2BB", "other", second),
            ("3CC", "carl", None),
        ] {
            let mut user = remote(sid, &format!("{sid}{nick}"), nick);
            user.account = account.map(str::to_owned);
            user.bot = account.is_some();
            user.oper = account.is_some();
            assert!(server.accept_remote_user(user).is_none());
        }
        server.remote_join("#a", "3CCcarl", MemberPrefix::default(), 0);
        let source = "n!u@h".to_owned();
        server.remote_batch_open("2BB", "B".into(), source, target.into(), false, 1, None);
        for (index, text) in ["one", "two"].into_iter().enumerate() {
            let id = crate::s2s::batch_line_msgid("B", index, false);
            assert!(server.remote_batch_line("2BB", "n!u@h", target, false, Some(&id), text));
        }
        (server, got, links)
    }

    /// What was sent to bob and to the links, and is not read yet.
    fn unread(got: &mut MailboxRx, links: &mut [mpsc::Receiver<Bytes>; 2]) -> [String; 3] {
        let [origin, onward] = links.each_mut().map(sent_to);
        [drain_mailbox(got), origin, onward]
    }

    /// A multiline message from another server is from whoever began it. If
    /// they are renamed before its end, and somebody takes the nick, it does
    /// not get the name, the account or the marks of that one, nor does it
    /// go into their conversations.
    #[test]
    fn a_relayed_batch_is_from_who_began_it_not_from_who_has_the_nick_by_its_end() {
        for (began, other) in [(None, Some("acc")), (Some("acc"), None)] {
            for target in ["#a", "bob", "carl"] {
                let (server, mut got, mut links) = with_a_batch_of_n(target, [began, other]);
                assert!(server.remote_nick_change("2BBn", "gone"));
                assert!(server.remote_nick_change("2BBother", "n"));
                unread(&mut got, &mut links);
                server.remote_batch_close("2BB", "B", "n!u@h", target);

                let [seen, origin, onward] = unread(&mut got, &mut links);
                let at = format!("{began:?} {target}: {seen}{origin}{onward}");
                assert_eq!(origin, "", "{at}");
                // Here.
                let lines: Vec<&str> = seen.lines().collect();
                assert_eq!(lines.len(), if target == "carl" { 0 } else { 2 }, "{at}");
                for line in lines {
                    assert!(
                        line.contains(&format!(":gone!u@h PRIVMSG {target} :")),
                        "{at}"
                    );
                    let tags = line.split(' ').next().unwrap_or_default();
                    for tag in ["account=acc", "bot", "draft/oper"] {
                        let has = tags.trim_start_matches('@').split(';').any(|t| t == tag);
                        assert_eq!(has, began.is_some(), "{tag} {at}");
                    }
                }
                // Further on, where the new nick is known by then.
                assert_eq!(onward.contains("gone!u@h"), target != "bob", "{at}");
                assert!(!onward.contains("n!u@h "), "{at}");
                // In the history.
                let key = match target {
                    "#a" => "#a".to_owned(),
                    _ => server.dm_key("gone", "bob"),
                };
                let stored = server.history.find(&key, "B");
                assert_eq!(stored.is_some(), target != "carl", "{at}");
                if let Some(stored) = stored {
                    assert_eq!(stored.account.as_deref(), began, "{at}");
                    assert_eq!(stored.source, "gone!u@h", "{at}");
                }
                let not_theirs = server.dm_key("n", "bob");
                assert!(server.history.find(&not_theirs, "B").is_none(), "{at}");
            }
        }
    }

    /// If a user of a third server wins the nick in a collision, whoever
    /// began the message is gone, and its lines would name the winner: it is
    /// dropped, like a single message that arrives then.
    #[test]
    fn a_relayed_batch_of_who_lost_the_nick_is_not_from_the_winner() {
        for (account, here) in [(None, false), (Some("acc"), false), (None, true)] {
            for target in ["#a", "bob", "carl"] {
                let (server, mut got, mut links) = with_a_batch_of_n(target, [account, None]);
                if here {
                    // (Killed, and the nick is taken on this server.)
                    server.remote_quit("2BBn", "Nick collision");
                    let _ = local_client(&server, 9, "n");
                } else {
                    let mut winner = remote("3CC", "1AAwinner", "n");
                    winner.account = Some("winner".to_owned());
                    assert!(server.accept_remote_user(winner).is_none());
                    assert_eq!(server.find_remote_user("n").unwrap().uid, "1AAwinner");
                }
                assert!(!server.remote_source_authorized("2BB", "n!u@h"));
                unread(&mut got, &mut links);
                server.remote_batch_close("2BB", "B", "n!u@h", target);
                let nothing = [String::new(), String::new(), String::new()];
                assert_eq!(unread(&mut got, &mut links), nothing, "{target}");
                for key in ["#a".to_owned(), server.dm_key("n", "bob")] {
                    assert!(server.history.find(&key, "B").is_none(), "{target}");
                }
                assert!(server.remote_batches.lock().is_empty());
            }
        }
    }

    /// A message that this server refuses, as it is not encrypted: whoever
    /// sent it is told, not whoever has their nick by its end, who would
    /// learn whom they wrote to.
    #[test]
    fn whoever_began_a_refused_batch_is_told() {
        let (server, mut got, mut links) = with_a_batch_of_n("bob", [None, None]);
        server.keys.set_config(crate::config::E2eeConfig {
            enabled: true,
            policy: crate::config::MessageE2ee::Required,
            ..Default::default()
        });
        assert!(server.remote_nick_change("2BBn", "gone"));
        assert!(server.remote_nick_change("2BBother", "n"));
        unread(&mut got, &mut links);
        server.remote_batch_close("2BB", "B", "n!u@h", "bob");
        let [seen, origin, _] = unread(&mut got, &mut links);
        assert_eq!(seen, "");
        assert!(
            origin.contains(" gone N ") && origin.contains("Your message to bob"),
            "{origin}"
        );
        assert!(!origin.contains(" n N "), "{origin}");
    }

    /// Whoever leaves before the end of their message, with nobody taking the
    /// nick, still sent it, as who they were.
    #[test]
    fn a_relayed_batch_of_who_left_is_still_theirs() {
        for account in [None, Some("acc")] {
            for target in ["#a", "bob"] {
                let (server, mut got, mut links) = with_a_batch_of_n(target, [account, None]);
                let key = match target {
                    "#a" => "#a".to_owned(),
                    _ => server.dm_key("n", "bob"),
                };
                server.remote_quit("2BBn", "bye");
                unread(&mut got, &mut links);
                server.remote_batch_close("2BB", "B", "n!u@h", target);
                let [seen, ..] = unread(&mut got, &mut links);
                assert_eq!(seen.matches(":n!u@h PRIVMSG ").count(), 2, "{seen}");
                assert_eq!(seen.contains("account=acc"), account.is_some(), "{seen}");
                let stored = server
                    .history
                    .find(&key, "B")
                    .expect("in their conversation");
                assert_eq!(stored.account.as_deref(), account);
            }
        }
    }

    /// A message of a server is not from the user whose nick is its name.
    #[test]
    fn a_relayed_batch_of_a_server_is_not_from_the_user_of_that_name() {
        let (server, mut got, _links) = with_a_batch_of_n("#a", [Some("acc"), None]);
        let _ = drain_mailbox(&mut got);
        server.remote_batch_open("2BB", "S".into(), "n".into(), "#a".into(), true, 1, None);
        assert!(server.remote_batch_line("2BB", "n", "#a", true, Some("S"), "hi"));
        assert!(server.remote_nick_change("2BBn", "gone"));
        assert!(server.remote_nick_change("2BBother", "n"));
        let _ = drain_mailbox(&mut got);
        server.remote_batch_close("2BB", "S", "n", "#a");
        assert_eq!(drain_mailbox(&mut got), "@msgid=S :n NOTICE #a :hi\r\n");
    }

    /// Whoever logs in before the end of their message sent it as that
    /// account, also in the conversation it belongs to from then on.
    #[test]
    fn a_relayed_batch_of_who_logs_in_meanwhile_is_from_the_account() {
        let (server, mut got, _links) = with_a_batch_of_n("bob", [None, None]);
        server.remote_account("2BBn", Some("acc"));
        server.remote_batch_close("2BB", "B", "n!u@h", "bob");
        let seen = drain_mailbox(&mut got);
        assert_eq!(seen.matches("account=acc").count(), 2, "{seen}");
        let key = server.dm_key("n", "bob");
        assert!(key.contains("a:acc"));
        assert!(server.history.find(&key, "B").is_some());
    }

    /// Whoever logs in (or out) and is renamed, and then leaves before the
    /// end of their message, sent it as who they were last: also when it ends
    /// because the time is up, or the link went down.
    #[tokio::test]
    async fn a_relayed_batch_of_who_left_is_from_who_they_were_last() {
        for (before, last) in [(None, Some("acc")), (Some("acc"), None)] {
            for target in ["#a", "bob", "carl"] {
                for end in ["closed", "expired", "link lost", "replaced"] {
                    let at = format!("{before:?} {target} {end}");
                    let (server, mut got, mut links) = with_a_batch_of_n(target, [before, None]);
                    server.remote_account("2BBn", last);
                    assert!(server.remote_nick_change("2BBn", "gone"));
                    let key = match target {
                        "#a" => "#a".to_owned(),
                        _ => server.dm_key("gone", "bob"),
                    };
                    if end == "replaced" {
                        // (Another user under the nick, and that one renamed.)
                        server.remote_insert("gone".into(), remote("3CC", "3CCnew", "gone"));
                        assert!(server.remote_nick_change("3CCnew", "new"));
                    } else {
                        server.remote_quit("2BBn", "bye");
                    }
                    // Somebody has the first nick, but not the last.
                    assert!(server.remote_nick_change("2BBother", "n"));
                    unread(&mut got, &mut links);
                    match end {
                        "expired" => {
                            let mut open = server.remote_batches.lock();
                            let batch = open.get_mut("B").expect("open");
                            batch.opened = batch
                                .opened
                                .checked_sub(crate::session::CLIENT_BATCH_TIMEOUT * 2)
                                .expect("booted long ago");
                            drop(open);
                            server.flush_expired_remote_batch("2BB", "B");
                        }
                        "link lost" => server.flush_remote_batches_of("2BB").await,
                        _ => server.remote_batch_close("2BB", "B", "n!u@h", target),
                    }
                    let [seen, _, onward] = unread(&mut got, &mut links);
                    let to = if target == "carl" { &onward } else { &seen };
                    assert!(
                        to.contains(":gone!u@h ") || to.contains(" gone!u@h "),
                        "{at}: {to}"
                    );
                    assert!(!seen.contains(":n!") && !onward.contains("n!u@h "), "{at}");
                    assert_eq!(
                        seen.contains("account=acc"),
                        target != "carl" && last.is_some()
                    );
                    let stored = server.history.find(&key, "B");
                    assert_eq!(stored.is_some(), target != "carl", "{at}");
                    if let Some(stored) = stored {
                        assert_eq!(stored.account.as_deref(), last, "{at}");
                        assert_eq!(stored.source, "gone!u@h", "{at}");
                    }
                    assert!(server.remote_batches.lock().is_empty(), "{at}");
                }
            }
        }
    }

    /// Somebody else who leaves does not change whom an open message is
    /// from, not even with the same uid (they start again with their server).
    #[test]
    fn a_relayed_batch_stays_with_its_sender_when_others_leave() {
        for target in ["#a", "bob"] {
            for same_uid in [false, true] {
                let (server, mut got, _links) = with_a_batch_of_n(target, [None, Some("acc")]);
                let key = match target {
                    "#a" => "#a".to_owned(),
                    _ => server.dm_key("n", "bob"),
                };
                if same_uid {
                    server.remote_quit("2BBn", "bye");
                    let mut next = remote("2BB", "2BBn", "next");
                    next.account = Some("acc".to_owned());
                    assert!(server.accept_remote_user(next).is_none());
                    server.remote_quit("2BBn", "bye");
                } else {
                    server.remote_quit("2BBother", "bye");
                }
                let _ = drain_mailbox(&mut got);
                server.remote_batch_close("2BB", "B", "n!u@h", target);
                let seen = drain_mailbox(&mut got);
                assert_eq!(seen.matches(":n!u@h PRIVMSG ").count(), 2, "{seen}");
                assert!(!seen.contains("account=acc"), "{seen}");
                let stored = server.history.find(&key, "B").expect("stored");
                assert_eq!(stored.account, None);
            }
        }
    }

    /// Logins, renames and departures while a relayed message is being
    /// committed: it goes, once, into the conversation whose order is held,
    /// from the sender that conversation is with. So a redaction there either
    /// finds the message or marks it.
    #[test]
    fn a_change_while_a_relayed_batch_ends_does_not_split_it() {
        type Change = fn(&Server);
        let changes: [(&str, Change); 6] = [
            ("login", |s| s.remote_account("2BBn", Some("acc"))),
            ("rename", |s| {
                assert!(s.remote_nick_change("2BBn", "gone"));
                assert!(s.remote_nick_change("2BBother", "n"));
            }),
            ("login, rename", |s| {
                s.remote_account("2BBn", Some("acc"));
                assert!(s.remote_nick_change("2BBn", "gone"));
                assert!(s.remote_nick_change("2BBother", "n"));
            }),
            ("login, quit", |s| {
                s.remote_account("2BBn", Some("acc"));
                s.remote_quit("2BBn", "bye");
            }),
            ("login, rename, quit", |s| {
                s.remote_account("2BBn", Some("acc"));
                assert!(s.remote_nick_change("2BBn", "gone"));
                assert!(s.remote_nick_change("2BBother", "n"));
                s.remote_quit("2BBn", "bye");
            }),
            ("recipient's login", |s| {
                let bob = s.find_client("bob").expect("here");
                bob.data.lock().account = Some("bobacc".to_owned());
            }),
        ];
        for (name, change) in changes {
            for point in ["sender", "ordered", "settled"] {
                for target in ["#a", "bob"] {
                    let at = format!("{name} at {point}, to {target}");
                    let (server, mut got, _links) = with_a_batch_of_n(target, [None, None]);
                    let server = Arc::new(server);
                    let _ = drain_mailbox(&mut got);
                    let alone = |server: &Server| {
                        let sender = server.remote_user_by_uid("2BBn").expect("here");
                        match target {
                            "#a" => "#a".to_owned(),
                            _ => server.dm_key_with_remote("bob", &sender),
                        }
                    };
                    let early = alone(&server);
                    let sender = server.remote_user_by_uid("2BBn").expect("here");
                    let (once, held) = (Arc::new(Mutex::new(false)), Arc::new(Mutex::new(false)));
                    {
                        let (server, once, held) = (server.clone(), once.clone(), held.clone());
                        let (early, hook) = (early.clone(), server.open_hook.clone());
                        *hook.0.lock() = Some(Box::new(move |now| {
                            if now == "settled" {
                                let stripe = &server.history_order[history_order_stripe(&early)];
                                *held.lock() = stripe.try_lock().is_none();
                            }
                            if now == point && !std::mem::replace(&mut *once.lock(), true) {
                                change(&server);
                            }
                        }));
                    }
                    server.remote_batch_close("2BB", "B", "n!u@h", target);
                    *server.open_hook.0.lock() = None;
                    assert!(*once.lock(), "{at}");

                    let seen = drain_mailbox(&mut got);
                    assert_eq!(seen.matches(" PRIVMSG ").count(), 2, "{at}: {seen}");
                    // As they were before the change, if that came too late.
                    let logs_in = name.starts_with("login");
                    let renamed = name.contains("rename");
                    let late = point == "settled";
                    let nick = if renamed && !late { "gone" } else { "n" };
                    let account = (logs_in && !late).then_some("acc");
                    assert_eq!(
                        seen.contains("account=acc"),
                        account.is_some(),
                        "{at}: {seen}"
                    );
                    assert!(
                        seen.contains(&format!(":{nick}!u@h PRIVMSG ")),
                        "{at}: {seen}"
                    );
                    let mut then = sender;
                    then.account = account.map(str::to_owned);
                    let key = match target {
                        "#a" => "#a".to_owned(),
                        _ if late => early.clone(),
                        _ => server.dm_key_with_remote("bob", &then),
                    };
                    let stored = server.history.find(&key, "B").expect(&at);
                    assert_eq!(stored.account.as_deref(), account, "{at}");
                    assert_eq!(stored.source, format!("{nick}!u@h"), "{at}");
                    if key == early {
                        assert!(*held.lock(), "{at}: under its order");
                    } else {
                        assert!(server.history.find(&early, "B").is_none(), "{at}");
                    }
                }
            }
        }
    }

    /// Whoever changes their nick is never seen as gone, in between.
    #[test]
    fn a_remote_user_is_found_throughout_a_nick_change() {
        let (server, _got, _links) = with_a_batch_of_n("#a", [None, None]);
        let epoch = server.remote_user_by_uid("2BBn").expect("here").epoch;
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                for _ in 0..10_000 {
                    assert!(server.remote_nick_change("2BBn", "gone"));
                    assert!(server.remote_nick_change("2BBn", "n"));
                }
                done.store(true, Ordering::SeqCst);
            });
            let mut missed = 0;
            while !done.load(Ordering::SeqCst) {
                missed += usize::from(server.remote_user_in_epoch("2BBn", &epoch).is_none());
            }
            assert_eq!(missed, 0);
        });
        assert_eq!(server.remote_users.len(), 3, "and is there once");
    }

    /// A redaction by whoever began the message, under the nick they have by
    /// then, finds it: while its lines still come, and after its end.
    #[test]
    fn a_relayed_batch_is_redacted_by_who_began_it() {
        for target in ["#a", "bob"] {
            for after in [false, true] {
                let (server, mut got, mut links) = with_a_batch_of_n(target, [None, Some("acc")]);
                assert!(server.remote_nick_change("2BBn", "gone"));
                assert!(server.remote_nick_change("2BBother", "n"));
                unread(&mut got, &mut links);
                let key = match target {
                    "#a" => "#a".to_owned(),
                    _ => server.dm_key("gone", "bob"),
                };
                if after {
                    server.remote_batch_close("2BB", "B", "n!u@h", target);
                    assert!(server.history.find(&key, "B").is_some());
                }
                server.remote_redact("2BBn", target, "B", "", None);
                if !after {
                    server.remote_batch_close("2BB", "B", "n!u@h", target);
                }
                let [seen, ..] = unread(&mut got, &mut links);
                assert_eq!(seen.matches("PRIVMSG").count(), if after { 2 } else { 0 });
                assert!(server.history.find(&key, "B").is_none(), "{target} {after}");
                assert!(server.remote_batches.lock().is_empty());
            }
        }
    }

    #[test]
    fn a_relayed_batch_longer_than_a_sendq_reaches_the_client_whole() {
        let server = test_server();
        let lines: Vec<String> = (0..10).map(|i| format!("line {i}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        for multiline in [false, true] {
            // A SendQ of four lines, empty, and a message of ten.
            let (entry, mut rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 4);
            entry.data.lock().nick = "bob".to_owned();
            if multiline {
                entry.set_caps(caps_of(&[
                    crate::cap::Cap::Batch,
                    crate::cap::Cap::Multiline,
                ]));
            }
            let (channel, _) = server.get_or_create_channel("#a", "#a");
            channel.data.lock().members.insert(
                1,
                Member {
                    entry: entry.clone(),
                    prefix: MemberPrefix::default(),
                },
            );
            relay_batch_from_peer(&server, if multiline { "M" } else { "P" }, "#a", &lines);
            assert!(!entry.overflowed());
            let got = drain_mailbox(&mut rx);
            assert_eq!(got.matches("PRIVMSG #a :line ").count(), 10, "{got}");
            assert_eq!(got.contains("BATCH +"), multiline, "{got}");
            let order: Vec<usize> = (0..10)
                .map(|i| got.find(&format!(":line {i}\r\n")).unwrap_or(usize::MAX))
                .collect();
            assert!(order.is_sorted(), "{got}");
        }
    }

    #[test]
    fn a_relayed_batch_reaches_each_device_as_it_negotiated() {
        let server = test_server();
        let (plain, mut plain_rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        let (device, mut device_rx) = ClientEntry::new(2, "127.0.0.1".to_owned(), 64);
        plain.data.lock().nick = "bob".to_owned();
        device.set_caps(caps_of(&[
            crate::cap::Cap::Batch,
            crate::cap::Cap::Multiline,
            crate::cap::Cap::MessageTags,
        ]));
        plain.attach(device);
        server.claim_nick("bob", &plain);
        relay_batch_from_peer(&server, "D", "bob", &["one", "", "two"]);
        let plain_got = drain_mailbox(&mut plain_rx);
        let device_got = drain_mailbox(&mut device_rx);
        // The device without the cap: the lines alone, no frame, no blank
        // line, no reference to a batch it never saw.
        assert_eq!(
            plain_got,
            ":n!u@h PRIVMSG bob :one\r\n:n!u@h PRIVMSG bob :two\r\n"
        );
        // The one with it: the whole batch.
        assert!(device_got.contains(" BATCH +"), "{device_got}");
        assert!(device_got.contains("PRIVMSG bob :\r\n"), "{device_got}");
        assert!(device_got.contains(" BATCH -"), "{device_got}");
        // A local line in a batch, the same way.
        let event = crate::deliver::Event::new(":a!u@h PRIVMSG bob :x".to_owned())
            .with_batch(crate::cap::Cap::Multiline, "r".to_owned());
        crate::deliver::to_client(&plain, &event);
        crate::deliver::to_client_capped(&plain, &event, crate::cap::Cap::Multiline);
        assert_eq!(drain_mailbox(&mut plain_rx), ":a!u@h PRIVMSG bob :x\r\n");
        assert_eq!(
            drain_mailbox(&mut device_rx),
            "@batch=r :a!u@h PRIVMSG bob :x\r\n".repeat(2)
        );
    }

    #[test]
    fn a_redaction_under_the_old_name_cancels_a_batch_collected_across_a_rename() {
        let server = test_server();
        // An operator of the channel sees a STATUSMSG batch to `@#old` too.
        let (_op, mut op_rx) = local_in_channel(&server, 1, "op", "#old", true);
        for target in ["#old", "@#old"] {
            // A control batch, not redacted, and one redacted under `#old`.
            for (msgid, text, redact) in [("C", "kept", false), ("B", "gone", true)] {
                if server.find_channel("#old").is_none() {
                    assert!(server.rename_channel("#new", "#old").is_ok());
                }
                server.remote_batch_open(
                    "2BB",
                    msgid.to_owned(),
                    "n!u@h".to_owned(),
                    target.to_owned(),
                    false,
                    1,
                    None,
                );
                assert!(server.remote_batch_line("2BB", "n!u@h", target, false, Some(msgid), text));
                assert!(server.rename_channel("#old", "#new").is_ok());
                if redact {
                    // A peer that has not seen the rename yet redacts under
                    // `#old`.
                    server.remote_redact("2BBaaa", "#OLD", msgid, "", None);
                }
                server.remote_batch_close("2BB", msgid, "n!u@h", target);
                assert_eq!(server.remote_batch_frames(msgid), 0);
            }
            assert!(server.history.find("#new", "B").is_none(), "{target}");
            let got = drain_mailbox(&mut op_rx);
            assert!(got.contains(" :kept\r\n"), "{target}: {got}");
            assert!(!got.contains("gone"), "{target}: {got}");
            server.history.redact_all("#new", "C");
        }
    }

    #[test]
    fn a_redaction_under_the_old_name_finds_a_batch_committed_before_a_rename() {
        let server = test_server();
        let (bob, mut bob_rx) = local_in_channel(&server, 1, "bob", "#old", false);
        bob.set_caps(caps_of(&[crate::cap::Cap::MessageRedaction]));
        relay_batch_from_peer(&server, "B", "#old", &["one", "two"]);
        assert!(server.rename_channel("#old", "#new").is_ok());
        // A new channel takes the old name, with a message of its own.
        let (carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#old", false);
        relay_batch_from_peer(&server, "C", "#old", &["mine"]);
        drain_mailbox(&mut bob_rx);
        drain_mailbox(&mut carol_rx);
        // A peer that has not seen the rename redacts under `#old`.
        server.remote_redact("2BBaaa", "#old", "B", "", None);
        assert!(server.history.find("#new", "B").is_none());
        let got = drain_mailbox(&mut bob_rx);
        assert!(got.contains("REDACT #new B"), "{got}");
        assert!(drain_mailbox(&mut carol_rx).is_empty());
        // The channel under the name now keeps its own message.
        assert!(server.history.find("#old", "C").is_some());
        server.remote_redact("2BBaaa", "#old", "C", "", None);
        assert!(server.history.find("#old", "C").is_none());
        drain_mailbox(&mut bob_rx);
        drain_mailbox(&mut carol_rx);
        // A message in neither ring (left memory, maybe still on disk) while
        // another channel has the old name: no telling whose it was, so
        // neither channel sees the redaction (its source and reason).
        carol.set_caps(caps_of(&[crate::cap::Cap::MessageRedaction]));
        server.remote_redact("2BBaaa", "#old", "Z", "private reason", None);
        assert!(drain_mailbox(&mut bob_rx).is_empty());
        assert!(drain_mailbox(&mut carol_rx).is_empty());
        // With the old name free, it is the renamed channel's.
        let reused = server.find_channel("#old").expect("#old");
        reused.data.lock().members.clear();
        server.reap_channel("#old");
        server.remote_redact("2BBaaa", "#old", "Y", "private reason", None);
        assert!(drain_mailbox(&mut bob_rx).contains("REDACT #new Y :private reason"));
    }

    #[test]
    fn a_name_renamed_away_twice_routes_a_redaction_to_the_channel_holding_it() {
        let server = test_server();
        let (bob, mut bob_rx) = local_in_channel(&server, 1, "bob", "#a", false);
        bob.set_caps(caps_of(&[crate::cap::Cap::MessageRedaction]));
        relay_batch_from_peer(&server, "B", "#a", &["one", "two"]);
        assert!(server.rename_channel("#a", "#b").is_ok());
        // A new `#a`, renamed away too: the first route is kept.
        let (carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#a", false);
        carol.set_caps(caps_of(&[crate::cap::Cap::MessageRedaction]));
        relay_batch_from_peer(&server, "C", "#a", &["mine"]);
        assert!(server.rename_channel("#a", "#c").is_ok());
        drain_mailbox(&mut bob_rx);
        drain_mailbox(&mut carol_rx);
        // A peer that saw neither rename redacts under `#a`.
        server.remote_redact("2BBaaa", "#a", "B", "private reason", None);
        assert!(server.history.find("#b", "B").is_none());
        assert!(drain_mailbox(&mut bob_rx).contains("REDACT #b B :private reason"));
        assert!(drain_mailbox(&mut carol_rx).is_empty());
        server.remote_redact("2BBaaa", "#a", "C", "", None);
        assert!(server.history.find("#c", "C").is_none());
        assert!(drain_mailbox(&mut carol_rx).contains("REDACT #c C"));
        assert!(drain_mailbox(&mut bob_rx).is_empty());
        // One in no history in memory: either may have held it, so
        // neither sees its source and reason.
        server.remote_redact("2BBaaa", "#a", "Z", "private reason", None);
        assert!(drain_mailbox(&mut bob_rx).is_empty());
        assert!(drain_mailbox(&mut carol_rx).is_empty());
    }

    #[test]
    fn a_redaction_under_the_old_name_reaches_a_reaped_registered_channel_s_history() {
        let server = test_server();
        assert!(server.register_channel("#old", "founder"));
        let (_bob, _bob_rx) = local_in_channel(&server, 1, "bob", "#old", false);
        relay_batch_from_peer(&server, "B", "#old", &["one", "two"]);
        assert!(server.rename_channel("#old", "#new").is_ok());
        // Everyone leaves: the entry goes, the registered history stays.
        // Something (a task still busy with it) keeps hold of the entry
        // throughout: held is not listed, and its route still follows the
        // history.
        let channel = server.find_channel("#new").expect("#new");
        channel.data.lock().members.clear();
        server.reap_channel("#new");
        assert!(server.find_channel("#new").is_none());
        assert!(server.history.find("#new", "B").is_some());
        // A peer that has not seen the rename redacts under `#old`: the
        // next JOIN of `#new` does not replay it.
        server.remote_redact("2BBaaa", "#old", "B", "", None);
        assert!(server.history.find("#new", "B").is_none());
        // Again, but `#new` is joined again (a new entry) and renamed on
        // before the redaction comes: its route follows the history.
        let (carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#new", false);
        carol.set_caps(caps_of(&[crate::cap::Cap::MessageRedaction]));
        relay_batch_from_peer(&server, "E", "#new", &["kept"]);
        assert!(server.rename_channel("#new", "#later").is_ok());
        drain_mailbox(&mut carol_rx);
        server.remote_redact("2BBaaa", "#old", "E", "", None);
        assert!(server.history.find("#later", "E").is_none());
        assert!(drain_mailbox(&mut carol_rx).contains("REDACT #later E"));
        drop(channel);
    }

    #[test]
    fn a_redaction_racing_a_completing_batch_leaves_nothing_behind() {
        let server = test_server();
        let (bob, mut bob_rx) = local_in_channel(&server, 1, "bob", "#a", false);
        bob.set_caps(caps_of(&[crate::cap::Cap::MessageRedaction]));
        // Hold the channel's history order so the batch's end and the
        // redaction both wait for it, then let them race.
        let order = server.history_order("#a");
        let closing = {
            let server = server.clone();
            std::thread::spawn(move || relay_batch_from_peer(&server, "B", "#a", &["one", "two"]))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        let redacting = {
            let server = server.clone();
            std::thread::spawn(move || server.remote_redact("2BBaaa", "#a", "B", "", None))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        drop(order);
        closing.join().expect("the end of the batch");
        redacting.join().expect("the redaction");
        // Whichever went first, the message is not left in the history, and a
        // client that saw it saw its redaction after it.
        assert!(server.history.find("#a", "B").is_none());
        let got = drain_mailbox(&mut bob_rx);
        if let Some(shown) = got.find("PRIVMSG #a :one") {
            assert!(got[shown..].contains("REDACT"), "{got}");
        }
    }

    #[test]
    fn an_unfinished_batch_is_delivered_after_its_timeout_or_link_loss() {
        let server = test_server();
        let (_bob, mut bob_rx) = local_in_channel(&server, 1, "bob", "#a", false);
        for msgid in ["T", "L"] {
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "n!u@h".to_owned(),
                "#a".to_owned(),
                false,
                1,
                None,
            );
            let text = format!("{msgid} one");
            assert!(server.remote_batch_line("2BB", "n!u@h", "#a", false, Some(msgid), &text));
        }
        // Not yet expired: nothing to flush.
        assert_eq!(server.next_expired_remote_batch("2BB"), None);
        // `T` waited longer than a batch may.
        {
            let mut open = server.remote_batches.lock();
            let batch = open.get_mut("T").expect("collected");
            batch.opened = batch
                .opened
                .checked_sub(crate::session::CLIENT_BATCH_TIMEOUT * 2)
                .expect("an earlier instant");
        }
        assert_eq!(
            server.next_expired_remote_batch("2BB"),
            Some(("T".to_owned(), 3))
        );
        server.flush_expired_remote_batch("2BB", "T");
        assert!(server.history.find("#a", "T").is_some());
        assert!(server.history.find("#a", "L").is_none());
        assert!(drain_mailbox(&mut bob_rx).contains("PRIVMSG #a :T one"));
        // `L`'s link drops before it ends: it is delivered with what came.
        server.drop_link("2BB");
        assert!(server.history.find("#a", "L").is_some());
        assert!(drain_mailbox(&mut bob_rx).contains("PRIVMSG #a :L one"));
        assert_eq!(server.remote_batch_frames("L"), 0);
    }

    #[test]
    fn a_batch_completing_across_a_nick_change_reaches_the_renamed_user() {
        let server = test_server();
        let (robert, mut robert_rx) = ClientEntry::new(1, "127.0.0.1".to_owned(), 64);
        robert.data.lock().nick = "bob".to_owned();
        server.claim_nick("bob", &robert);
        server.remote_batch_open(
            "2BB",
            "D".to_owned(),
            "n!u@h".to_owned(),
            "bob".to_owned(),
            false,
            1,
            None,
        );
        assert!(server.remote_batch_line("2BB", "n!u@h", "bob", false, Some("D"), "hi"));
        // The end waits for the conversation's order under the old name ...
        let order = server.history_order(&server.dm_key("n", "bob"));
        let closing = {
            let server = server.clone();
            std::thread::spawn(move || server.remote_batch_close("2BB", "D", "n!u@h", "bob"))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        // ... while bob becomes robert, and someone else takes `bob`.
        robert.data.lock().nick = "robert".to_owned();
        server.release_nick("bob");
        server.claim_nick("robert", &robert);
        server.retarget_remote_batches("bob", "robert");
        let (other, mut other_rx) = ClientEntry::new(2, "127.0.0.1".to_owned(), 64);
        other.data.lock().nick = "bob".to_owned();
        server.claim_nick("bob", &other);
        drop(order);
        closing.join().expect("the end of the batch");
        assert!(drain_mailbox(&mut robert_rx).contains("PRIVMSG robert :hi"));
        assert_eq!(drain_mailbox(&mut other_rx), "");
    }

    /// A link with a member of `#g` behind it, whose queue (of `room`
    /// lines) is full; and a three-line message to `#g` from irc.b, not
    /// finished.
    fn batch_towards_a_full_link(
        server: &Arc<Server>,
        sid: &str,
        uid: &str,
        room: usize,
    ) -> (LinkHandle, mpsc::Receiver<Bytes>) {
        let (tx, rx) = mpsc::channel(room);
        let link = LinkHandle::new(
            sid.to_owned(),
            "irc.x".to_owned(),
            "d".to_owned(),
            tx.clone(),
        );
        server.register_link(link.clone());
        assert!(server.route_authorize(sid, sid));
        assert!(server.accept_remote_user(remote(sid, uid, uid)).is_none());
        server.remote_join("#g", uid, MemberPrefix::default(), 0);
        for _ in 0..room {
            tx.try_send(Bytes::from_static(b"filler")).expect("room");
        }
        (link, rx)
    }

    /// An operator's SQUIT takes a link down at once: what it leaves
    /// unfinished goes out without another wait for room downstream.
    #[tokio::test]
    async fn a_squit_link_goes_without_waiting_for_room_for_its_batches() {
        let server = test_server();
        let (link_b, _rx_b) = link_handle("2BB", "irc.b");
        server.register_link(link_b.clone());
        assert!(server.route_authorize("2BB", "2BB"));
        let _ = local_in_channel(&server, 1, "alice", "#g", false);
        let (_link_c, _rx_c) = batch_towards_a_full_link(&server, "3CC", "3CCcarol", 2);
        server.remote_batch_open(
            "2BB",
            "M".to_owned(),
            "n!u@h".to_owned(),
            "#g".to_owned(),
            false,
            1,
            None,
        );
        assert!(server.remote_batch_line("2BB", "n!u@h", "#g", false, Some("M"), "line"));
        assert!(server.squit_link("irc.b", "bye").is_some());
        tokio::time::timeout(std::time::Duration::from_secs(2), server.end_link(&link_b))
            .await
            .expect("the link goes at once");
        assert!(server.remote_batches.lock().is_empty());
    }

    /// The links a peer's message goes out on can change while it waits for
    /// room: the room it gets is for the links it goes out on then.
    /// However often the links a peer's message goes out on change while it
    /// waits, the room it gets is for the links it goes out on then.
    #[tokio::test]
    async fn a_peer_s_batch_room_follows_every_change_of_its_links() {
        let server = test_server();
        let (link_b, _rx_b) = link_handle("2BB", "irc.b");
        server.register_link(link_b);
        assert!(server.route_authorize("2BB", "2BB"));
        let (_link_c, first) = batch_towards_a_full_link(&server, "3CC", "3CCcarol", 8);
        server.remote_batch_open(
            "2BB",
            "M".to_owned(),
            "n!u@h".to_owned(),
            "#g".to_owned(),
            false,
            1,
            None,
        );
        assert!(server.remote_batch_line("2BB", "n!u@h", "#g", false, Some("M"), "line"));
        let joining = {
            let server = server.clone();
            async move {
                // Each joins (full) while the message waits, then the one
                // before drains.
                let mut previous = first;
                let mut last = None;
                for sid in ["4DD", "5EE", "6FF", "7GG"] {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    let (link, rx) = batch_towards_a_full_link(&server, sid, &format!("{sid}u"), 8);
                    for _ in 0..8 {
                        previous.recv().await.expect("filler");
                    }
                    previous = rx;
                    last = Some(link);
                }
                for _ in 0..8 {
                    previous.recv().await.expect("filler");
                }
                (last, previous)
            }
        };
        let (room, (last, _rx)) =
            tokio::join!(server.room_for_remote_batch("2BB", "M", 3), joining);
        let last = last.expect("joined");
        assert!(
            last.reserved.lock().is_some(),
            "room held on the last link too"
        );
        drop(room);
    }

    /// A dropped link's unfinished message whose wait for room runs out
    /// (the flush's bound, shared with one before it) still takes room on a
    /// link that joined during the wait, before it goes out.
    #[tokio::test]
    async fn a_dropped_link_s_batch_whose_wait_runs_out_takes_room_on_a_link_that_joined() {
        let server = Arc::new(test_server());
        let (link_b, _rx_b) = link_handle("2BB", "irc.b");
        server.register_link(link_b);
        assert!(server.route_authorize("2BB", "2BB"));
        let (_link_c, mut rx_c) = batch_towards_a_full_link(&server, "3CC", "3CCcarol", 8);
        // Two messages of one line (three frames each), unfinished.
        for msgid in ["M", "N"] {
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "n!u@h".to_owned(),
                "#g".to_owned(),
                false,
                1,
                None,
            );
            assert!(server.remote_batch_line("2BB", "n!u@h", "#g", false, Some(msgid), "line"));
        }
        let flushing = {
            let server = server.clone();
            tokio::spawn(async move { server.flush_remote_batches_of("2BB").await })
        };
        // After two seconds irc.c has room for the first, which fills it
        // again; the second waits until the flush's bound.
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        for _ in 0..3 {
            rx_c.recv().await.expect("filler");
        }
        while server.remote_batches.lock().len() > 1 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        // While the second waits, a member behind irc.d joins.
        let (tx_d, _rx_d) = mpsc::channel(8);
        let link_d = LinkHandle::new("4DD".to_owned(), "irc.d".to_owned(), "d".to_owned(), tx_d);
        let held = Arc::new(AtomicBool::new(false));
        {
            let held = held.clone();
            *link_d.room_hook.0.lock() = Some(Box::new(move |point| {
                if point == "reserved" {
                    held.store(true, Ordering::SeqCst);
                }
            }));
        }
        server.register_link(link_d.clone());
        assert!(server.route_authorize("4DD", "4DD"));
        assert!(
            server
                .accept_remote_user(remote("4DD", "4DDdave", "dave"))
                .is_none()
        );
        server.remote_join("#g", "4DDdave", MemberPrefix::default(), 0);
        tokio::time::timeout(LINK_ROOM_WAIT + std::time::Duration::from_secs(3), flushing)
            .await
            .expect("the flush ends")
            .expect("joins");
        assert!(held.load(Ordering::SeqCst), "room taken on irc.d too");
        assert!(server.remote_batches.lock().is_empty());
    }

    /// A link joining during a wait for room that runs out: the room kept
    /// then is still held on it, not only on the links waited for.
    #[tokio::test]
    async fn a_peer_s_batch_whose_wait_runs_out_holds_room_on_a_link_that_joined() {
        let server = test_server();
        let (link_b, _rx_b) = link_handle("2BB", "irc.b");
        server.register_link(link_b);
        assert!(server.route_authorize("2BB", "2BB"));
        // irc.c stays full throughout.
        let (_link_c, _rx_c) = batch_towards_a_full_link(&server, "3CC", "3CCcarol", 8);
        server.remote_batch_open(
            "2BB",
            "M".to_owned(),
            "n!u@h".to_owned(),
            "#g".to_owned(),
            false,
            1,
            None,
        );
        assert!(server.remote_batch_line("2BB", "n!u@h", "#g", false, Some("M"), "line"));
        let waiting = {
            let server = server.clone();
            tokio::spawn(async move { server.room_for_remote_batch("2BB", "M", 3).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let (tx_d, _rx_d) = mpsc::channel(8);
        let link_d = LinkHandle::new("4DD".to_owned(), "irc.d".to_owned(), "d".to_owned(), tx_d);
        server.register_link(link_d.clone());
        assert!(server.route_authorize("4DD", "4DD"));
        assert!(
            server
                .accept_remote_user(remote("4DD", "4DDdave", "dave"))
                .is_none()
        );
        server.remote_join("#g", "4DDdave", MemberPrefix::default(), 0);
        let room =
            tokio::time::timeout(LINK_ROOM_WAIT + std::time::Duration::from_secs(3), waiting)
                .await
                .expect("the wait ends")
                .expect("joins");
        assert!(link_d.reserved.lock().is_some(), "room held on irc.d too");
        drop(room);
    }

    #[tokio::test]
    async fn a_peer_s_batch_gets_room_on_a_link_that_joined_while_it_waited() {
        let server = test_server();
        let (link_b, _rx_b) = link_handle("2BB", "irc.b");
        server.register_link(link_b);
        assert!(server.route_authorize("2BB", "2BB"));
        let (_link_c, mut rx_c) = batch_towards_a_full_link(&server, "3CC", "3CCcarol", 8);
        server.remote_batch_open(
            "2BB",
            "M".to_owned(),
            "n!u@h".to_owned(),
            "#g".to_owned(),
            false,
            1,
            None,
        );
        assert!(server.remote_batch_line("2BB", "n!u@h", "#g", false, Some("M"), "line"));
        let waiting = {
            let server = server.clone();
            tokio::spawn(async move { server.room_for_remote_batch("2BB", "M", 3).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        // While it waits, a member behind irc.d joins.
        let (tx_d, _rx_d) = mpsc::channel(8);
        let link_d = LinkHandle::new("4DD".to_owned(), "irc.d".to_owned(), "d".to_owned(), tx_d);
        server.register_link(link_d.clone());
        assert!(server.route_authorize("4DD", "4DD"));
        assert!(
            server
                .accept_remote_user(remote("4DD", "4DDdave", "dave"))
                .is_none()
        );
        server.remote_join("#g", "4DDdave", MemberPrefix::default(), 0);
        for _ in 0..3 {
            rx_c.recv().await.expect("filler");
        }
        let room = tokio::time::timeout(std::time::Duration::from_secs(2), waiting)
            .await
            .expect("room")
            .expect("joins");
        assert!(link_d.reserved.lock().is_some(), "room held on irc.d too");
        drop(room);
    }

    #[tokio::test]
    async fn a_dropped_link_s_unfinished_batches_wait_for_room_downstream() {
        let server = test_server();
        let (link_b, _rx_b) = link_handle("2BB", "irc.b");
        server.register_link(link_b);
        assert!(server.route_authorize("2BB", "2BB"));
        // A small queue towards irc.c, with a member of #g behind it.
        let (tx_c, mut rx_c) = mpsc::channel(8);
        server.register_link(LinkHandle::new(
            "3CC".to_owned(),
            "irc.c".to_owned(),
            "d".to_owned(),
            tx_c.clone(),
        ));
        assert!(server.route_authorize("3CC", "3CC"));
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCcarol", "carol"))
                .is_none()
        );
        let _ = local_in_channel(&server, 1, "alice", "#g", false);
        server.remote_join("#g", "3CCcarol", MemberPrefix::default(), 0);
        // Two messages from irc.b, three lines each, neither finished.
        for msgid in ["M1", "M2"] {
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "n!u@h".to_owned(),
                "#g".to_owned(),
                false,
                1,
                None,
            );
            for i in 0..3 {
                let id = if i == 0 {
                    msgid.to_owned()
                } else {
                    format!("{msgid}/{i}")
                };
                assert!(server.remote_batch_line("2BB", "n!u@h", "#g", false, Some(&id), "line"));
            }
        }
        // irc.c's queue holds 2 more lines; each message takes 5.
        for _ in 0..6 {
            tx_c.try_send(Bytes::from_static(b"filler")).expect("room");
        }
        let flushing = {
            let server = server.clone();
            tokio::spawn(async move { server.flush_remote_batches_of("2BB").await })
        };
        let pending = || server.remote_batches.lock().len();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(pending(), 2, "sent without room");
        let mut got = Vec::new();
        for _ in 0..6 {
            got.push(rx_c.recv().await.expect("filler"));
        }
        // One message goes out; the other waits for its own room.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(pending(), 1, "one at a time");
        while let Ok(line) = rx_c.try_recv() {
            got.push(line);
        }
        tokio::time::timeout(std::time::Duration::from_secs(2), flushing)
            .await
            .expect("finishes")
            .expect("joins");
        while let Ok(line) = rx_c.try_recv() {
            got.push(line);
        }
        assert_eq!(pending(), 0);
        let lines = got
            .iter()
            .filter(|l| String::from_utf8_lossy(l).contains(":line"))
            .count();
        assert_eq!(lines, 6, "every line, none dropped");
    }

    #[test]
    fn a_private_batch_goes_to_nobody_once_its_recipient_left() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        let (link_c, mut rx_c) = link_handle("3CC", "irc.c");
        server.register_link(link_c);
        assert!(server.route_authorize("3CC", "3CC"));
        // A local recipient, and a remote one, each leaving while a message
        // to it is collected; a new user takes the nick each time.
        let (bob, _bob_rx) = local_client(&server, 1, "bob");
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCcarol", "carol"))
                .is_none()
        );
        for (msgid, nick) in [("L", "bob"), ("R", "carol")] {
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "n!u@h".to_owned(),
                nick.to_owned(),
                false,
                1,
                None,
            );
            assert!(server.remote_batch_line("2BB", "n!u@h", nick, false, Some(msgid), "private"));
        }
        server.release_nick("bob");
        drop(bob);
        let (_new_bob, mut new_bob_rx) = local_client(&server, 2, "bob");
        server.remote_quit("3CCcarol", "bye");
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCcarl", "carol"))
                .is_none()
        );
        let _ = drain_mailbox(&mut new_bob_rx);
        while rx_c.try_recv().is_ok() {}
        server.remote_batch_close("2BB", "L", "n!u@h", "bob");
        server.remote_batch_close("2BB", "R", "n!u@h", "carol");
        assert_eq!(drain_mailbox(&mut new_bob_rx), "");
        assert!(rx_c.try_recv().is_err(), "the new carol's server got it");
        assert!(server.remote_batches.lock().is_empty());
        let key = server.dm_key("n", "bob");
        assert!(
            server
                .history
                .latest(&key, &crate::history::Selector::Latest, 10, false)
                .is_empty()
        );
    }

    /// The conversation with a remote user found already is that user's,
    /// even once its nick has gone to another user.
    #[test]
    fn a_dm_key_with_a_remote_user_found_is_that_user_s() {
        let server = test_server();
        assert!(server.route_authorize("3CC", "3CC"));
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCcarol", "carol"))
                .is_none()
        );
        let carol = server.find_remote_user("carol").unwrap();
        let key = server.dm_key("alice", "carol");
        // carol becomes caro, and dave takes "carol".
        let _ = server.remote_nick_change("3CCcarol", "caro");
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCdave", "carol"))
                .is_none()
        );
        assert_eq!(server.dm_key_with_remote("alice", &carol), key);
        assert_ne!(server.dm_key("alice", "carol"), key);
    }

    /// A remote user's record carries its own epoch: one found before its
    /// uid went to another user (its server restarted) is not that user.
    #[test]
    fn a_remote_user_s_identity_is_the_one_of_its_record() {
        let server = test_server();
        assert!(server.route_authorize("3CC", "3CC"));
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCcarol", "carol"))
                .is_none()
        );
        let old = server.find_remote_user("carol").unwrap();
        server.remote_quit("3CCcarol", "restart");
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCcarol", "carol"))
                .is_none()
        );
        let new = server.find_remote_user("carol").unwrap();
        assert_ne!(server.remote_identity(&old), server.remote_identity(&new));
        assert_ne!(server.remote_dm_identity(&old), server.dm_identity("carol"));
        assert!(server.remote_user_in_epoch(&old.uid, &old.epoch).is_none());
        // A nick change keeps it.
        let _ = server.remote_nick_change("3CCcarol", "caro");
        let renamed = server.find_remote_user("caro").unwrap();
        assert_eq!(
            server.remote_identity(&renamed),
            server.remote_identity(&new)
        );
    }

    /// A peer's message whose channel was renamed to a longer name is cut
    /// to fit the lines it goes out in under that name.
    #[test]
    fn a_peer_s_batch_is_cut_for_its_channel_s_name_now() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        let (_carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#a", false);
        let long = format!("#{}", "x".repeat(49));
        let max = crate::history::line_text_max("n!u@h".len(), "PRIVMSG", "#a".len());
        let text = "y".repeat(max);
        server.remote_batch_open(
            "2BB",
            "C".to_owned(),
            "n!u@h".to_owned(),
            "#a".to_owned(),
            false,
            1,
            None,
        );
        assert!(server.remote_batch_line("2BB", "n!u@h", "#a", false, Some("C"), &text));
        assert!(server.rename_channel("#a", &long).is_ok());
        // Listed after the rename moved those listed (see
        // `a_peer_s_batch_follows_a_rename_it_was_listed_after`).
        {
            let mut open = server.remote_batches.lock();
            let batch = open.get_mut("C").unwrap();
            batch.target = "#a".to_owned();
            batch.earlier.clear();
        }
        let _ = drain_mailbox(&mut carol_rx);
        server.remote_batch_close("2BB", "C", "n!u@h", "#a");
        let got = drain_mailbox(&mut carol_rx);
        assert!(got.contains(&format!("PRIVMSG {long} :")), "{got}");
        for line in got.split_inclusive("\r\n") {
            assert!(line.len() <= 512, "{} bytes: {line}", line.len());
        }
    }

    /// A remote recipient's uid comes back with its server restarted: the
    /// user under it is another one, and gets nothing. A nick change keeps
    /// it the same user.
    #[test]
    fn a_peer_s_private_batch_skips_a_reused_uid() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        let (link_c, mut rx_c) = link_handle("3CC", "irc.c");
        server.register_link(link_c);
        assert!(server.route_authorize("3CC", "3CC"));
        for (restarted, msgid) in [(true, "R"), (false, "N")] {
            assert!(
                server
                    .accept_remote_user(remote("3CC", "3CCcarol", "carol"))
                    .is_none()
            );
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "n!u@h".to_owned(),
                "carol".to_owned(),
                false,
                1,
                None,
            );
            assert!(server.remote_batch_line(
                "2BB",
                "n!u@h",
                "carol",
                false,
                Some(msgid),
                "private"
            ));
            if restarted {
                server.remote_quit("3CCcarol", "restart");
                assert!(
                    server
                        .accept_remote_user(remote("3CC", "3CCcarol", "carol"))
                        .is_none()
                );
            } else {
                let _ = server.remote_nick_change("3CCcarol", "caro");
                // Under the name it had, as from a peer before the change.
                let mut open = server.remote_batches.lock();
                let batch = open.get_mut(msgid).unwrap();
                batch.target = "carol".to_owned();
                batch.earlier.clear();
            }
            while rx_c.try_recv().is_ok() {}
            server.remote_batch_close("2BB", msgid, "n!u@h", "carol");
            let mut got = String::new();
            while let Ok(line) = rx_c.try_recv() {
                got.push_str(&String::from_utf8_lossy(&line));
            }
            assert_eq!(
                got.contains("private"),
                !restarted,
                "restarted: {restarted}: {got}"
            );
            server.remote_quit("3CCcarol", "bye");
        }
    }

    /// A rename that is done before the batch for its destination is
    /// listed leaves the batch under the old name: it goes to the user or
    /// channel it was opened for all the same, under the name it has now.
    #[test]
    fn a_peer_s_batch_follows_a_rename_it_was_listed_after() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        let (bob, mut bob_rx) = local_client(&server, 1, "bob");
        let (_carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#old", true);
        for (msgid, target) in [("U", "bob"), ("C", "#old"), ("S", "+#old")] {
            server.remote_batch_open(
                "2BB",
                msgid.to_owned(),
                "n!u@h".to_owned(),
                target.to_owned(),
                false,
                1,
                None,
            );
            assert!(server.remote_batch_line("2BB", "n!u@h", target, false, Some(msgid), "hi"));
        }
        bob.data.lock().nick = "robert".to_owned();
        server.release_nick("bob");
        server.claim_nick("robert", &bob);
        assert!(server.rename_channel("#old", "#new").is_ok());
        // The batches were listed after the rename moved those listed.
        for (msgid, target) in [("U", "bob"), ("C", "#old"), ("S", "+#old")] {
            let mut open = server.remote_batches.lock();
            let batch = open.get_mut(msgid).unwrap();
            batch.target = target.to_owned();
            batch.earlier.clear();
        }
        let _ = drain_mailbox(&mut carol_rx);
        for (msgid, target) in [("U", "bob"), ("C", "#old"), ("S", "+#old")] {
            server.remote_batch_close("2BB", msgid, "n!u@h", target);
        }
        assert!(drain_mailbox(&mut bob_rx).contains("PRIVMSG robert :hi"));
        let got = drain_mailbox(&mut carol_rx);
        assert!(got.contains("PRIVMSG #new :hi"), "{got}");
        assert!(got.contains("PRIVMSG +#new :hi"), "{got}");
        assert!(server.history.find("#new", "C").is_some());
        assert!(server.remote_batches.lock().is_empty());
    }

    #[test]
    fn a_channel_rename_waits_for_a_commit_under_either_name() {
        let server = test_server();
        let _ = local_in_channel(&server, 1, "bob", "#old", false);
        for held in ["#old", "#new"] {
            let (from, to) = if held == "#old" {
                ("#old", "#new")
            } else {
                ("#new", "#old")
            };
            let order = server.history_order(held);
            let renaming = {
                let server = server.clone();
                std::thread::spawn(move || server.rename_channel(from, to).is_ok())
            };
            std::thread::sleep(std::time::Duration::from_millis(50));
            // Not while a commit or redaction holds one of the names.
            assert!(server.find_channel(from).is_some());
            assert!(!renaming.is_finished());
            drop(order);
            assert!(renaming.join().expect("the rename"));
            assert!(server.find_channel(to).is_some());
        }
    }

    #[test]
    fn a_rename_is_announced_before_its_names_are_released() {
        let server = test_server();
        server.get_or_create_channel("#a", "#a");
        let mut held = (false, false);
        let renamed = server.rename_channel_then("#a", "#b", |channel| {
            held = (
                server.history_order_is_held("#a"),
                server.history_order_is_held("#b"),
            );
            assert_eq!(channel.data.lock().name, "#b");
        });
        assert!(renamed.is_ok());
        assert_eq!(held, (true, true));
        assert!(!server.history_order_is_held("#b"));
    }

    #[test]
    fn the_relayed_lines_of_old_batches_are_forgotten() {
        let mut relayed = RelayedLines::default();
        for i in 0..=MAX_RELAYED_BATCHES {
            relayed.note(&format!("b{i}"), &format!("b{i}/0"), None);
        }
        assert!(relayed.take("b0").is_empty());
        assert_eq!(relayed.take("b1"), ["b1/0"]);
        assert_eq!(relayed.lines.len(), MAX_RELAYED_BATCHES - 1);
    }

    #[test]
    fn a_late_history_record_follows_its_channel_and_skips_a_new_one() {
        let server = test_server();
        let msg = |id: &str| {
            Arc::new(crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: id.to_owned(),
                time_ms: 1,
                source: "n!u@h".to_owned(),
                account: None,
                kind: crate::history::MessageKind::PrivMsg,
                target: "#a".to_owned(),
                text: id.to_owned(),
            })
        };
        let ids = |folded: &str| -> Vec<String> {
            server
                .history
                .latest(folded, &crate::history::Selector::Latest, 10, true)
                .iter()
                .map(|m| m.msgid.clone())
                .collect()
        };
        let (old, _) = server.get_or_create_channel("#a", "#a");
        // Accepted under #a, recorded after a rename to #b: it goes to #b.
        assert!(server.rename_channel("#a", "#b").is_ok());
        server.record_channel_history("#a", Some(&old), msg("m1"));
        assert_eq!(ids("#b"), ["m1"]);
        assert!(ids("#a").is_empty());
        // A new #a is another channel: a late record of the old one stays
        // out of it, and still lands where the old one lives now.
        server.get_or_create_channel("#a", "#a");
        server.record_channel_history("#a", Some(&old), msg("m2"));
        assert!(ids("#a").is_empty());
        assert_eq!(ids("#b"), ["m1", "m2"]);
        // Once the old channel is gone and unregistered, nothing is kept.
        server.reap_channel("#b");
        server.record_channel_history("#b", Some(&old), msg("m3"));
        assert!(ids("#b").is_empty());
        // A registered name keeps history while no channel holds it …
        let (a, _) = server.get_or_create_channel("#r", "#r");
        assert!(server.register_channel("#r", "founder"));
        server.reap_channel("#r");
        server.record_channel_history("#r", None, msg("r1"));
        assert_eq!(ids("#r"), ["r1"]);
        // … but a late record of a channel that is gone is not kept: the
        // registration may be a later channel's. Here #r was dropped, a new
        // #r created, registered and emptied again before A's record came.
        server.drop_channel_registration("#r");
        let (b, _) = server.get_or_create_channel("#r", "#r");
        assert!(!Arc::ptr_eq(&a, &b));
        assert!(server.register_channel("#r", "founder"));
        server.reap_channel("#r");
        server.record_channel_history("#r", Some(&a), msg("r2"));
        assert!(!ids("#r").contains(&"r2".to_owned()));
        // Nor once a name's registration is dropped.
        server.drop_channel_registration("#r");
        server.record_channel_history("#r", None, msg("r3"));
        assert!(!ids("#r").contains(&"r3".to_owned()));
    }

    #[test]
    fn a_rename_never_lands_on_a_registered_name() {
        let server = test_server();
        server.get_or_create_channel("#a", "#a");
        assert!(server.register_channel("#b", "founder"));
        // The linked-server path calls this directly, without the command's
        // own check: the registered name (and its history) stays untouched.
        assert!(matches!(
            server.rename_channel("#a", "#b"),
            Err(RenameError::NameInUse)
        ));
        assert!(server.find_channel("#a").is_some());
        assert!(server.find_channel("#b").is_none());
        // A case change of the channel itself is still fine.
        assert!(server.rename_channel("#a", "#A").is_ok());
        // A registered channel's record follows it under its new name.
        assert!(server.register_channel("#a", "founder"));
        assert!(server.rename_channel("#a", "#c").is_ok());
        let record = server.registered_channels.get("#c").unwrap();
        assert_eq!(record.name, "#c");
        assert!(!server.is_channel_registered("#a"));
    }

    #[test]
    fn a_peers_credential_removal_revokes_upload_tokens_here() {
        let server = test_server();
        server
            .accounts
            .register("alice", pw("pw"), None, None)
            .unwrap();
        let created = server.accounts.info("alice").unwrap().key;
        let (token, _) = server
            .web_tokens
            .issue("alice", created, now_millis())
            .unwrap();
        let sync = |change: &dyn Fn(&mut crate::account::AccountRecord)| {
            let mut record = server.accounts.record("alice").unwrap();
            change(&mut record);
            record.updated_ms += 1;
            assert!(server.apply_remote_account(
                "alice",
                record.updated_ms,
                &record.encode_fields()
            ));
        };
        // Other changes leave the token alone...
        sync(&|r| r.email = Some("a@example.org".to_owned()));
        assert!(server.web_tokens.check(&token).is_some());
        // ...a new password from a linked server ends it.
        let other = crate::account::AccountStore::hash_password_random(pw("other")).unwrap();
        sync(&|r| r.password_hash = Some(other.clone()));
        assert!(server.web_tokens.check(&token).is_none());
    }

    #[test]
    fn an_older_record_with_a_newer_token_generation_revokes_upload_tokens() {
        let server = test_server();
        server
            .accounts
            .register("alice", pw("pw"), None, None)
            .unwrap();
        let created = server.accounts.info("alice").unwrap().key;
        let stale = server.accounts.record("alice").unwrap();
        // A local edit makes this server's record the newer one.
        let mut local = stale.clone();
        local.email = Some("a@example.org".to_owned());
        local.updated_ms += 10;
        assert!(server.accounts.apply_record_with(local, true, true));
        let (token, _) = server
            .web_tokens
            .issue("alice", created, now_millis())
            .unwrap();
        // The peer removed a credential before our edit; its record is
        // older but carries the bumped token generation.
        let mut removal = stale;
        crate::account::void_login_tokens(&mut removal);
        removal.updated_ms += 1;
        assert!(server.apply_remote_account("alice", removal.updated_ms, &removal.encode_fields()));
        assert!(server.web_tokens.check(&token).is_none());
    }

    #[test]
    fn a_closed_net_batch_delivers_plain() {
        let server = test_server();
        let (alice, mut rx) = local_in_channel(&server, 1, "alice", "#g", false);
        alice.set_caps(caps_of(&[crate::cap::Cap::Batch]));
        let batch = crate::deliver::NetBatch::new("nj1".to_owned(), "netjoin", "irc.test");
        let join = crate::deliver::Event::new(":bob!u@h JOIN #g".to_owned());
        batch.deliver(&alice, &join);
        batch.deliver(&alice, &join);
        batch.close();
        batch.deliver(&alice, &join);
        let seen = drain_mailbox(&mut rx);
        let lines: Vec<&str> = seen.lines().filter(|l| !l.is_empty()).collect();
        assert_eq!(lines.len(), 5, "{seen}");
        assert!(lines[0].contains("BATCH +nj1 netjoin"), "{seen}");
        assert!(lines[1].starts_with("@batch=nj1 "), "{seen}");
        assert!(lines[2].starts_with("@batch=nj1 "), "{seen}");
        assert!(lines[3].contains("BATCH -nj1"), "{seen}");
        assert!(!lines[4].contains("batch"), "{seen}");
    }

    #[test]
    fn server_events_never_borrow_a_users_tags() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        let mut user = remote("2BB", "2BBsvc", "services");
        user.account = Some("svcacct".to_owned());
        user.oper = true;
        assert!(server.accept_remote_user(user).is_none());
        let by_server = server.remote_event("services", ":services MODE #g +n".to_owned());
        let by_user = server.remote_event("services!u@h", ":services!u@h MODE #g +n".to_owned());
        let caps = caps_of(&[
            crate::cap::Cap::ServerTime,
            crate::cap::Cap::AccountTag,
            crate::cap::Cap::OperTag,
        ]);
        let server_line = String::from_utf8_lossy(&by_server.render_for(caps)).into_owned();
        let user_line = String::from_utf8_lossy(&by_user.render_for(caps)).into_owned();
        assert!(server_line.contains("time="), "{server_line}");
        assert!(!server_line.contains("account="), "{server_line}");
        assert!(!server_line.contains("draft/oper"), "{server_line}");
        assert!(user_line.contains("account=svcacct"), "{user_line}");
    }

    #[test]
    fn remote_events_carry_time_account_bot_and_oper_tags() {
        use crate::cap::Cap;
        let server = test_server();
        let (alice, mut alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);
        let (_carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#g", false);
        alice.set_caps(caps_of(&[
            Cap::ServerTime,
            Cap::AccountTag,
            Cap::MessageTags,
            Cap::OperTag,
            Cap::SetName,
        ]));
        assert!(server.route_authorize("2BB", "2BB"));
        let mut bob = remote("2BB", "2BBbob", "bob");
        bob.account = Some("bobacct".to_owned());
        bob.bot = true;
        bob.oper = true;
        assert!(server.accept_remote_user(bob).is_none());
        server.remote_join("#g", "2BBbob", MemberPrefix::default(), 0);
        let joined = drain_mailbox(&mut alice_rx);
        for tag in ["time=", "account=bobacct", "bot", "draft/oper"] {
            assert!(joined.contains(tag), "JOIN lacks {tag}: {joined}");
        }
        let _ = drain_mailbox(&mut carol_rx);

        server.remote_setname("2BBbob", "New Name");
        server.remote_topic("#g", "2BBbob", "bob", 99, "hi");
        server.remote_part("#g", "2BBbob", "bye");
        let seen = drain_mailbox(&mut alice_rx);
        for command in [" SETNAME ", " TOPIC ", " PART "] {
            let line = seen
                .lines()
                .find(|l| l.contains(command))
                .unwrap_or_default();
            assert!(!line.is_empty(), "{command} missing: {seen}");
            assert!(
                line.starts_with('@') && line.contains("account=bobacct") && line.contains("time="),
                "{line}"
            );
            assert!(
                line.contains(";bot") && line.contains("draft/oper"),
                "{line}"
            );
        }
        // A client without the caps sees plain lines.
        let plain = drain_mailbox(&mut carol_rx);
        assert!(
            !plain.contains('@') || !plain.lines().any(|l| l.starts_with('@')),
            "{plain}"
        );
    }

    #[test]
    fn remote_away_and_account_reach_capable_members_only() {
        let server = test_server();
        let (alice, mut alice_rx) = local_in_channel(&server, 1, "alice", "#g", false);
        let (_carol, mut carol_rx) = local_in_channel(&server, 2, "carol", "#g", false);
        alice.set_caps(crate::cap::CapSet::from_bits(
            crate::cap::Cap::AwayNotify.bit() | crate::cap::Cap::AccountNotify.bit(),
        ));

        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBbob", "bob"))
                .is_none()
        );
        server.remote_join("#g", "2BBbob", MemberPrefix::default(), 0);
        let _ = drain_mailbox(&mut alice_rx);
        let _ = drain_mailbox(&mut carol_rx);

        server.remote_away("2BBbob", Some("brb"));
        server.remote_account("2BBbob", Some("bobacc"));

        let alice_saw = drain_mailbox(&mut alice_rx);
        assert!(
            alice_saw.contains("AWAY :brb") && alice_saw.contains("ACCOUNT bobacc"),
            "capable member missed notifications: {alice_saw:?}"
        );
        let carol_saw = drain_mailbox(&mut carol_rx);
        assert!(
            !carol_saw.contains("AWAY") && !carol_saw.contains("ACCOUNT"),
            "incapable member got cap-gated notifications: {carol_saw:?}"
        );

        // The state itself is updated for WHOIS etc.
        let bob = server.find_remote_user("bob").unwrap();
        assert_eq!(bob.away.as_deref(), Some("brb"));
        assert_eq!(bob.account.as_deref(), Some("bobacc"));

        // Coming back clears the state.
        server.remote_away("2BBbob", None);
        assert!(server.find_remote_user("bob").unwrap().away.is_none());
    }

    #[test]
    fn a_remote_nick_change_follows_into_direct_calls() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBaaa", "Anna"))
                .is_none()
        );
        let call = crate::calls::Call {
            caller: "anna".to_owned(),
            callee: "bob".to_owned(),
            caller_key: "n:anna".to_owned(),
            callee_key: Some("n:bob".to_owned()),
            caller_at: crate::calls::Binding { user: 0, conn: 0 },
            caller_remote: Some("2BBaaa".to_owned()),
            callee_user: Some(7),
            callee_at: None,
            established: true,
            started_ms: 1,
            lost_since: None,
        };
        assert!(server.calls.offer("d2bbx", call));
        assert!(server.remote_nick_change("2BBaaa", "Anna2"));
        let call = server.calls.call("d2bbx").unwrap();
        assert_eq!(
            (call.caller.as_str(), call.caller_key.as_str()),
            ("anna2", "n:anna2")
        );
    }

    #[test]
    fn remote_nick_change_collision_smaller_uid_wins() {
        let server = test_server();
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(server.route_authorize("3CC", "3CC"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBaaa", "anna"))
                .is_none()
        );
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCbbb", "bea"))
                .is_none()
        );

        // The smaller uid renames onto "bea": the incumbent (larger uid) is
        // killed and the rename goes through.
        assert!(server.remote_nick_change("2BBaaa", "bea"));
        assert_eq!(server.find_remote_user("bea").unwrap().uid, "2BBaaa");
        assert!(!server.remote_uid_authorized("3CC", "3CCbbb"));

        // A larger uid renaming onto an existing nick loses and is dropped.
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCccc", "cora"))
                .is_none()
        );
        assert!(!server.remote_nick_change("3CCccc", "bea"));
        assert!(server.find_remote_user("cora").is_none());
        assert_eq!(server.find_remote_user("bea").unwrap().uid, "2BBaaa");
    }

    /// A server where `alice` (local), and `bob` and `eve` behind two links
    /// are in `#c`, with what is sent to the links.
    fn server_with_two_links() -> (Arc<Server>, [mpsc::Receiver<Bytes>; 2]) {
        let server = test_server();
        let link = |sid: &str, uid: &str, nick: &str| {
            let (tx, rx) = mpsc::channel::<Bytes>(64);
            let name = format!("irc.{sid}");
            let handle = LinkHandle::new(sid.to_owned(), name, String::new(), tx);
            server.try_register_link(handle).unwrap();
            assert!(server.accept_remote_user(remote(sid, uid, nick)).is_none());
            server.remote_join("#c", uid, MemberPrefix::default(), 0);
            rx
        };
        let links = [link("2BB", "2BBbob", "bob"), link("3CC", "3CCeve", "eve")];
        (server, links)
    }

    fn sent_to(link: &mut mpsc::Receiver<Bytes>) -> String {
        std::iter::from_fn(|| link.try_recv().ok())
            .map(|line| String::from_utf8_lossy(&line).into_owned())
            .collect()
    }

    /// Whoever loses a nick collision here is gone here, so no later line
    /// about them gets past this server: every link hears of it now, not only
    /// the one towards their server.
    #[test]
    fn every_link_hears_of_the_loser_of_a_collision() {
        let kill = |uid: &str| format!("KILL {uid} :Nick collision\r\n");
        // An introduction takes eve's nick.
        let (server, mut links) = server_with_two_links();
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBnew", "eve"))
                .is_none()
        );
        for link in &mut links {
            assert_eq!(sent_to(link), kill("3CCeve"));
        }
        assert_eq!(server.find_remote_user("eve").unwrap().uid, "2BBnew");
        // Their server confirms, which must not hit the winner.
        server.remote_quit("3CCeve", "Nick collision");
        assert_eq!(server.find_remote_user("eve").unwrap().uid, "2BBnew");

        // bob takes eve's nick, or eve bob's: eve loses both ways.
        for (uid, nick, survives) in [("2BBbob", "eve", true), ("3CCeve", "bob", false)] {
            let (server, mut links) = server_with_two_links();
            for sid in ["2BB", "3CC"] {
                server.link_answered(sid, "1AA"); // has read our burst
            }
            assert_eq!(server.remote_nick_change(uid, nick), survives);
            for link in &mut links {
                assert_eq!(sent_to(link), kill("3CCeve"));
            }
            assert!(server.remote_user_by_uid("3CCeve").is_none());
            assert_eq!(server.find_remote_user(nick).unwrap().uid, "2BBbob");
            let channel = server.find_channel("#c").unwrap();
            assert_eq!(channel.data.lock().remote_members.len(), 1);
        }
    }

    /// A local user a peer's line removes is gone when the next line is read,
    /// not when the connection's own task gets to it: that line may be about
    /// a new channel of the name.
    #[test]
    fn a_local_user_killed_by_a_link_is_gone_at_once() {
        type Killer = fn(&Arc<Server>);
        let killers: [Killer; 3] = [
            |server| {
                let winner = remote("0ZZ", "0ZZ1", "alice");
                assert!(server.accept_remote_user(winner).is_none());
            },
            |server| {
                let other = remote("0ZZ", "0ZZ1", "zoe");
                assert!(server.accept_remote_user(other).is_none());
                assert!(server.remote_nick_change("0ZZ1", "alice"));
            },
            |server| server.kill_by_uid("1AA1", "Nick collision"),
        ];
        for (n, kill) in killers.into_iter().enumerate() {
            let server = test_server();
            let (tx, mut link) = mpsc::channel::<Bytes>(64);
            let handle = LinkHandle::new("0ZZ".to_owned(), "irc.z".to_owned(), String::new(), tx);
            server.try_register_link(handle).unwrap();
            server.link_answered("0ZZ", "1AA"); // has read our burst
            let (alice, _alice_rx) = local_in_channel(&server, 1, "alice", "#mine", true);
            let (_, mut dave_rx) = local_in_channel(&server, 2, "dave", "#ours", true);
            let ours = server.find_channel("#ours").unwrap();
            alice.data.lock().channels.insert("#ours".to_owned());
            ours.data.lock().members.insert(
                1,
                Member {
                    entry: alice.clone(),
                    prefix: MemberPrefix::default(),
                },
            );
            kill(&server);
            assert!(server.find_channel("#mine").is_none(), "{n}");
            assert!(server.find_client("alice").is_none(), "{n}");
            assert_eq!(sent_to(&mut link), "QUIT 1AA1 :Nick collision\r\n", "{n}");

            // The connection's end finds nothing left to do.
            server.teardown_user(&alice, "Nick collision");
            assert_eq!(sent_to(&mut link), "", "{n}");
            let quits: String = std::iter::from_fn(|| dave_rx.try_recv().ok())
                .map(|out| match out {
                    Outbound::Line(line) => String::from_utf8_lossy(&line).into_owned(),
                    Outbound::Close(_) => String::new(),
                })
                .collect();
            assert_eq!(quits.matches("QUIT").count(), 1, "{n}: {quits}");
        }
    }

    /// Its connection was running a command while the user was removed.
    #[test]
    fn what_a_removed_user_still_did_is_undone_at_the_end_of_its_connection() {
        let server = test_server();
        let (alice, _rx) = local_in_channel(&server, 1, "alice", "#a", true);
        server.kill_by_uid("1AA1", "Nick collision");
        assert!(server.find_channel("#a").is_none());

        let (channel, _, guard) = server.begin_join("#b", "#b");
        channel.data.lock().members.insert(
            1,
            Member {
                entry: alice.clone(),
                prefix: MemberPrefix::default(),
            },
        );
        alice.data.lock().channels.insert("#b".to_owned());
        alice.data.lock().nick = "ally".to_owned();
        drop(guard);
        assert!(server.claim_nick("ally", &alice));

        server.teardown_user(&alice, "Nick collision");
        assert!(server.find_channel("#b").is_none());
        assert!(server.find_client("ally").is_none());
    }

    /// One that is still registering keeps its own way out: its connection
    /// may be introducing it to the links right now.
    #[test]
    fn a_client_that_is_still_registering_is_only_asked_to_go() {
        let server = test_server();
        let (alice, _rx) = local_client(&server, 1, "alice");
        alice.data.lock().registered = false;
        let winner = remote("0ZZ", "0ZZ1", "alice");
        assert!(server.accept_remote_user(winner).is_none());
        assert!(alice.was_killed());
        assert!(server.find_client("alice").is_some());
        server.teardown_user(&alice, "Nick collision");
        assert!(server.find_client("alice").is_none());
        assert_eq!(server.find_remote_user("alice").unwrap().uid, "0ZZ1");
    }

    /// Dropped channels are kept only as long as a link may be bringing one
    /// back, and only a few of each name.
    #[test]
    fn dropped_channels_do_not_pile_up() {
        let server = test_server();
        let drop_one = || {
            let _ = server.get_or_create_channel("#c", "#c");
            server.reap_channel("#c");
        };
        drop_one();
        assert!(server.reaped.lock().channels.is_empty(), "nobody is linked");
        let (tx, _link) = mpsc::channel::<Bytes>(64);
        server.register_link(LinkHandle::new(
            "2BB".to_owned(),
            "irc.b".to_owned(),
            String::new(),
            tx,
        ));
        for _ in 0..MAX_REAPED + 3 {
            drop_one();
        }
        let kept: Vec<u64> = {
            let reaped = server.reaped.lock();
            reaped.channels.iter().map(|old| old.created_at).collect()
        };
        assert_eq!(kept.len(), MAX_REAPED_OF_A_NAME);
        assert!(kept.is_sorted_by(|a, b| a < b), "{kept:?}");

        server.forget_reaped();
        assert_eq!(server.reaped.lock().channels.len(), MAX_REAPED_OF_A_NAME);
        let Some(long_ago) = Instant::now().checked_sub(REAPED_KEPT) else {
            return; // this machine has only just started
        };
        for old in server.reaped.lock().channels.iter_mut().take(3) {
            old.at = long_ago;
        }
        server.forget_reaped();
        let mut reaped = server.reaped.lock();
        assert_eq!(reaped.newest("#c"), kept.last().copied());
        assert!(reaped.take("#c", kept[3]).is_some());
        assert!(reaped.take("#c", kept[3]).is_none());
        assert_eq!((reaped.channels.len(), reaped.size), (0, 0));
    }

    /// However many names there are and whatever their lists hold, dropped
    /// channels take only so much memory: the oldest ones go.
    #[test]
    fn dropped_channels_of_many_names_do_not_pile_up() {
        for (masks, all_fit) in [(0, false), (MAX_LIST_ENTRIES, false), (0, true)] {
            let server = test_server();
            let (tx, _link) = mpsc::channel::<Bytes>(64);
            let link = LinkHandle::new("2BB".to_owned(), "irc.b".to_owned(), String::new(), tx);
            server.register_link(link);
            let count = if all_fit { MAX_REAPED } else { MAX_REAPED + 5 };
            for n in 0..count {
                let name = format!("#c{n}");
                let (channel, _) = server.get_or_create_channel(&name, &name);
                for mask in 0..masks {
                    let ban = Ban {
                        mask: format!("*!*@{mask}.{}", "x".repeat(200)),
                        set_by: "bob".to_owned(),
                        set_at: 1,
                    };
                    channel.data.lock().bans.push(ban);
                }
                server.reap_channel(&name);
            }
            let reaped = server.reaped.lock();
            let sizes: usize = reaped.channels.iter().map(|old| old.size).sum();
            assert_eq!(sizes, reaped.size);
            assert!(reaped.size <= MAX_REAPED_BYTES, "{}", reaped.size);
            assert_eq!(reaped.newest("#c0").is_some(), all_fit);
            assert!(reaped.newest(&format!("#c{}", count - 1)).is_some());
            if masks == 0 {
                assert_eq!(reaped.channels.len(), MAX_REAPED);
            } else {
                assert!(reaped.channels.len() < MAX_REAPED);
                assert!(reaped.size > MAX_REAPED_BYTES / 2, "{}", reaped.size);
            }
        }
    }

    /// Whoever creates a channel anew at the very moment it is dropped gets a
    /// younger one all the same.
    #[test]
    fn a_channel_created_while_the_last_one_is_dropped_is_younger() {
        let server = Arc::new(test_server());
        let (tx, _link) = mpsc::channel::<Bytes>(64);
        let link = LinkHandle::new("2BB".to_owned(), "irc.b".to_owned(), String::new(), tx);
        server.register_link(link);
        let start = Arc::new(std::sync::Barrier::new(2));
        const ROUNDS: usize = 3000;
        let dropping = std::thread::spawn({
            let (server, start) = (server.clone(), start.clone());
            move || {
                for n in 0..ROUNDS {
                    start.wait();
                    server.reap_channel(&format!("#c{n}"));
                    start.wait();
                }
            }
        });
        let mut same = 0;
        for n in 0..ROUNDS {
            let name = format!("#c{n}");
            let (old, _) = server.get_or_create_channel(&name, &name);
            // Dropped or not, it takes a moment to say what it was like.
            old.data.lock().bans = vec![
                Ban {
                    mask: "*!*@x".to_owned(),
                    set_by: "bob".to_owned(),
                    set_at: 1
                };
                50
            ];
            let created_at = old.data.lock().created_at;
            start.wait();
            let new = loop {
                let (new, created) = server.get_or_create_channel(&name, &name);
                if created {
                    break new;
                }
            };
            same += usize::from(new.data.lock().created_at <= created_at);
            start.wait();
        }
        dropping.join().unwrap();
        assert_eq!(same, 0, "of {ROUNDS} are not younger");
    }

    /// The question whether a peer has seen a change is an extra line: on a
    /// link whose queue is held for a block, or just busy, it waits, and
    /// closes nothing.
    #[tokio::test]
    async fn asking_a_busy_peer_takes_nobodys_room() {
        let change = |n: u32| Bytes::from(format!("SMODE #c irc.a 100 +l {n}\r\n"));
        let ping = |n: u32| format!("PING :settings:{n}\r\n");
        let linked = |slots: usize| {
            let server = Arc::new(test_server());
            let (tx, rx) = mpsc::channel(slots);
            let link = LinkHandle::new("2BB".to_owned(), "irc.b".to_owned(), String::new(), tx);
            server.register_link(link.clone());
            (server, link, rx)
        };
        let ok = |link: &LinkHandle| !link.overflowed.load(Ordering::SeqCst);

        // A block that takes all the room, one of its lines a change.
        let (_server, link, mut rx) = linked(4);
        let block = [change(1), change(2), change(3), change(4)];
        link.send_reserved(&block).await;
        assert!(ok(&link));
        let block: String = block.iter().map(|l| String::from_utf8_lossy(l)).collect();
        assert_eq!(sent_to(&mut rx), block);
        // It asks with the next change, or when the peer says anything.
        link.answered("1AA", "irc.a");
        assert_eq!(sent_to(&mut rx), ping(4));

        // The same with a room held by who sends.
        let (server, link, mut rx) = linked(4);
        let room = server.room_on_links_for(&["2BB".to_owned()], 4).await;
        for n in 1..=4 {
            link.send(change(n));
        }
        drop(room);
        assert!(ok(&link));
        assert_eq!(sent_to(&mut rx), block);
        link.send(change(5));
        assert_eq!(
            sent_to(&mut rx),
            "SMODE #c irc.a 100 +l 5\r\n".to_owned() + &ping(5)
        );

        // A queue that is filling up.
        let (_server, link, mut rx) = linked(4);
        for _ in 0..3 {
            link.send(Bytes::from_static(b"X\r\n"));
        }
        link.send(change(1));
        assert!(ok(&link));
        assert!(!sent_to(&mut rx).contains("PING"));
    }

    #[test]
    fn remote_quit_notifies_shared_members_once() {
        let server = test_server();
        let (_alice, mut alice_rx) = local_in_channel(&server, 1, "alice", "#a", false);
        {
            // alice is also in #b.
            let (channel, _) = server.get_or_create_channel("#b", "#b");
            let entry = server.find_client("alice").unwrap();
            entry.data.lock().channels.insert("#b".to_owned());
            channel.data.lock().members.insert(
                1,
                Member {
                    entry,
                    prefix: MemberPrefix::default(),
                },
            );
        }
        assert!(server.route_authorize("2BB", "2BB"));
        assert!(
            server
                .accept_remote_user(remote("2BB", "2BBbob", "bob"))
                .is_none()
        );
        server.remote_join("#a", "2BBbob", MemberPrefix::default(), 0);
        server.remote_join("#b", "2BBbob", MemberPrefix::default(), 0);
        let _ = drain_mailbox(&mut alice_rx);

        server.remote_quit("2BBbob", "gone");
        let seen = drain_mailbox(&mut alice_rx);
        assert_eq!(
            seen.matches("QUIT").count(),
            1,
            "QUIT must be deduped across shared channels: {seen:?}"
        );
        // Membership and index are fully purged.
        assert!(
            server
                .find_channel("#a")
                .is_none_or(|c| c.data.lock().remote_members.is_empty())
        );
        assert!(
            server
                .find_channel("#b")
                .is_none_or(|c| c.data.lock().remote_members.is_empty())
        );
    }

    /// Drain a link mailbox (the peer-facing byte stream) into one string.
    fn drain_link(rx: &mut mpsc::Receiver<Bytes>) -> String {
        let mut out = String::new();
        while let Ok(bytes) = rx.try_recv() {
            out.push_str(&String::from_utf8_lossy(&bytes));
        }
        out
    }

    #[test]
    fn burst_sends_users_memberships_topic_modes_and_lists() {
        let server = test_server(); // our SID is "1AA"
        let (alice, _alice_rx) = local_in_channel(&server, 1, "alice", "#g", true);
        alice.data.lock().away = Some("afk".to_owned());
        {
            let channel = server.find_channel("#g").unwrap();
            let mut d = channel.data.lock();
            d.topic = Some(Topic {
                text: "burst me".to_owned(),
                set_by: "alice".to_owned(),
                set_at: 42,
            });
            d.modes.moderated = true;
            d.modes.key = Some("sekret".to_owned());
            d.bans.push(Ban {
                mask: "*!*@bad.example".to_owned(),
                set_by: "alice".to_owned(),
                set_at: 42,
            });
        }
        // A remote user routed via another peer must also be bursted (multi-hop).
        assert!(server.route_authorize("3CC", "3CC"));
        assert!(
            server
                .accept_remote_user(remote("3CC", "3CCbob", "bob"))
                .is_none()
        );
        server.remote_join("#g", "3CCbob", MemberPrefix::default(), 0);

        let (tx, mut rx) = mpsc::channel::<Bytes>(256);
        server.register_link(LinkHandle::new(
            "2BB".to_owned(),
            "irc.b".to_owned(),
            "B".to_owned(),
            tx,
        ));
        server.burst_to_peer("2BB");

        let burst = drain_link(&mut rx);
        assert!(
            burst.contains("UID 1AA 1AA1"),
            "local user missing: {burst}"
        );
        assert!(
            burst.contains("SAWAY 1AA1 :afk"),
            "away state missing: {burst}"
        );
        assert!(
            burst.contains("UID 3CC 3CCbob"),
            "routed remote user missing: {burst}"
        );
        assert!(
            burst.contains("SJOIN #g 1AA1 o"),
            "membership with op prefix missing: {burst}"
        );
        assert!(
            burst.contains("SJOIN #g 3CCbob -"),
            "remote membership missing: {burst}"
        );
        assert!(
            burst.contains("STOPIC #g * alice 42 :burst me"),
            "topic missing: {burst}"
        );
        assert!(
            burst.contains("SMODE #g *") && burst.contains("+mnt") && burst.contains("sekret"),
            "modes missing: {burst}"
        );
        assert!(
            burst.contains("+b *!*@bad.example"),
            "ban list missing: {burst}"
        );
        // The burst ends with a marker the peer can wait on.
        assert!(burst.contains("PING :1AA"), "end-of-burst missing: {burst}");
    }
}
