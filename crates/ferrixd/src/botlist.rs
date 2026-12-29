//! The bots of a channel: the lists of `obby.world/channel-bots`, and which
//! bots of plugins the operators of a channel brought in or were asked for.
//!
//! [`BotLists`] keeps an index of everybody with the umode `+B`, on this server
//! and on linked ones. Whatever may change it calls [`BotLists::touch`]; a task
//! then builds it anew and tells each client that wants the lists what is
//! different from what it was told before. A client only hears of a channel it
//! is in, and of the bots of plugins that anybody may talk to.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Notify;

use crate::cap::Cap;
use crate::session::Session;
use crate::state::{ChannelEntry, ClientEntry, Server};
use crate::wire::Line;

/// The type of the batch around a list.
pub const BATCH_TYPE: &str = "obby.world/bot-list";
/// All about one bot, base64 of a JSON object.
pub const INFO_TAG: &str = "obby.world/bot-info";
/// The names of a bot's commands, or no value if this server does not know
/// them.
pub const NAMES_TAG: &str = "draft/bot-cmds";
/// Longest [`INFO_TAG`] before base64: all tags of a server have to fit into
/// 4094 bytes. A bot with more to tell is listed without, and asked by the
/// client.
const MAX_INFO: usize = 2700;
/// Longest value of [`NAMES_TAG`].
const MAX_NAMES: usize = 400;
/// Changes within this time are told together.
const PAUSE: Duration = Duration::from_millis(200);
/// How long a request waits for an answer.
const REQUEST_SECS: u64 = 7 * 86_400;
/// How long after a refusal nobody can ask for that bot again.
const DENIED_SECS: u64 = 86_400;
/// Most bots in one batch; the others come after [`PAUSE`].
const AT_ONCE: usize = 256;
/// How long to wait for clients that do not read what they have got.
const STALLED: Duration = Duration::from_secs(1);
/// Longest text with a request, in characters.
pub const MAX_MESSAGE: usize = 200;

/// Someone with the umode `+B`.
#[derive(Debug)]
struct Seen {
    uid: String,
    nick: String,
    mask: String,
    realname: String,
    /// Folded names.
    channels: HashSet<String>,
    /// The plugin whose bot this is, if it is one of this server.
    plugin: Option<String>,
}

/// What a client was last told about a bot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Told {
    /// What the client knows the bot by.
    id: String,
    nick: String,
    mask: String,
    hash: u64,
}

/// A bot as one client is to see it.
struct Item {
    told: Told,
    /// Folded names of the channels both are in.
    channels: Vec<String>,
    info: Option<serde_json::Value>,
    names: Option<String>,
}

impl Item {
    fn line(&self, event: &str) -> Bytes {
        let mut tags = NAMES_TAG.to_owned();
        if let Some(names) = &self.names {
            let _ = write!(tags, "={names}");
        }
        if let Some(info) = &self.info {
            let mut info = info.clone();
            info["event"] = event.into();
            let _ = write!(tags, ";{INFO_TAG}={}", STANDARD.encode(info.to_string()));
        }
        Bytes::from(format!("@{tags} :{} TAGMSG *\r\n", self.told.mask))
    }
}

fn gone(told: &Told) -> Bytes {
    let info = json!({"event": "remove", "bot_id": told.id, "nick": told.nick});
    Bytes::from(format!(
        "@{INFO_TAG}={} :{} TAGMSG *\r\n",
        STANDARD.encode(info.to_string()),
        told.mask
    ))
}

/// What the operators of one channel did about bots.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Record {
    /// Plugins whose bots they brought in.
    pub added: Vec<String>,
    /// Who asked for one, one request for each bot.
    pub requests: Vec<Request>,
}

/// A request to bring a bot into a channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// The plugin whose bot it is.
    pub plugin: String,
    /// The nick of who asked.
    pub by: String,
    /// What they said about it.
    pub message: String,
    /// When (Unix seconds): asked, or refused if `denied`.
    pub at: u64,
    /// Whether an operator refused.
    pub denied: bool,
}

/// Why a request is not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum NoRequest {
    /// Somebody asked already.
    Waiting,
    /// It was refused, and can be repeated after so many seconds.
    Denied(u64),
}

impl Record {
    fn tidy(&mut self, now: u64) {
        self.requests.retain(|r| {
            let keep = if r.denied { DENIED_SECS } else { REQUEST_SECS };
            now.saturating_sub(r.at) < keep
        });
    }

    /// Somebody asks for a bot.
    ///
    /// # Errors
    ///
    /// Says why not now.
    pub fn ask(&mut self, request: Request) -> Result<(), NoRequest> {
        let now = request.at;
        self.tidy(now);
        match self.requests.iter().find(|r| r.plugin == request.plugin) {
            Some(r) if r.denied => {
                let left = DENIED_SECS.saturating_sub(now.saturating_sub(r.at));
                Err(NoRequest::Denied(left))
            }
            Some(_) => Err(NoRequest::Waiting),
            None => {
                self.requests.push(request);
                Ok(())
            }
        }
    }

    /// The request for `plugin`'s bot is refused; the one that waited.
    pub fn deny(&mut self, plugin: &str, now: u64) -> Option<Request> {
        self.tidy(now);
        let request = self
            .requests
            .iter_mut()
            .find(|r| r.plugin == plugin && !r.denied)?;
        let asked = request.clone();
        request.denied = true;
        request.at = now;
        Some(asked)
    }

    /// `plugin`'s bot was brought in; the request this answers.
    fn add(&mut self, plugin: &str) -> Option<Request> {
        if !self.added.iter().any(|p| p == plugin) {
            self.added.push(plugin.to_owned());
        }
        let at = self.requests.iter().position(|r| r.plugin == plugin)?;
        let request = self.requests.remove(at);
        (!request.denied).then_some(request)
    }
}

/// See the module's description.
#[derive(Debug)]
pub struct BotLists {
    /// Goes up with every change of the index.
    version: AtomicU64,
    index: Mutex<(u64, Arc<Vec<Seen>>)>,
    wake: Arc<Notify>,
    running: AtomicBool,
    /// By folded name of the channel.
    records: Mutex<HashMap<String, Record>>,
}

impl Default for BotLists {
    fn default() -> Self {
        Self {
            version: AtomicU64::new(1),
            index: Mutex::default(),
            wake: Arc::default(),
            running: AtomicBool::new(false),
            records: Mutex::default(),
        }
    }
}

impl BotLists {
    /// A bot came, went, changed its nick or its commands.
    pub fn touch(&self) {
        self.version.fetch_add(1, Ordering::SeqCst);
        self.wake.notify_one();
    }

    /// These modes of a channel changed: `+q` and `+a` say who learns which
    /// bots are in it.
    pub fn modes_changed(&self, flags: &str) {
        if flags.contains(['q', 'a']) {
            self.touch();
        }
    }

    /// The task that tells of changes, once somebody wants to hear of them.
    fn start(&self, server: &Arc<Server>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let (server, wake) = (Arc::downgrade(server), self.wake.clone());
        tokio::spawn(async move {
            loop {
                wake.notified().await;
                tokio::time::sleep(PAUSE).await;
                let Some(server) = server.upgrade() else {
                    return;
                };
                // Whoever is behind gets the next part in the next round.
                let (mut behind, mut moving) = (false, false);
                for user in server.clients_snapshot() {
                    if let Some(sent) = update(&server, &user) {
                        behind = true;
                        moving |= sent > 0;
                    }
                }
                if behind {
                    if !moving {
                        tokio::time::sleep(STALLED).await;
                    }
                    wake.notify_one();
                }
            }
        });
    }

    fn index(&self, server: &Server) -> Arc<Vec<Seen>> {
        let mut index = self.index.lock();
        let version = self.version.load(Ordering::SeqCst);
        if index.0 != version {
            *index = (version, Arc::new(all_bots(server)));
        }
        index.1.clone()
    }

    /// What is saved about a channel.
    #[must_use]
    pub fn record(&self, folded: &str) -> Record {
        let mut record = self.records.lock().get(folded).cloned().unwrap_or_default();
        record.tidy(crate::state::now_unix());
        record
    }

    /// Change what is saved about a channel.
    pub fn change<R>(
        &self,
        server: &Server,
        folded: &str,
        change: impl FnOnce(&mut Record) -> R,
    ) -> R {
        let mut records = self.records.lock();
        let mut record = records.remove(folded).unwrap_or_default();
        let result = change(&mut record);
        let store = server.chanreg_store();
        if record == Record::default() {
            if let Some(store) = store {
                store.save_channel_bots(folded, None);
            }
        } else {
            if let (Some(store), Ok(json)) = (store, serde_json::to_string(&record)) {
                store.save_channel_bots(folded, Some(&json));
            }
            records.insert(folded.to_owned(), record);
        }
        result
    }

    /// Take over what was saved: a channel that is not registered begins anew
    /// after a restart.
    pub fn load(&self, server: &Server, rows: Vec<(String, String)>) {
        for (folded, json) in rows {
            match serde_json::from_str(&json) {
                Ok(record) if server.is_channel_registered(&folded) => {
                    self.records.lock().insert(folded, record);
                }
                _ => self.change(server, &folded, |_| {}),
            }
        }
    }

    /// A channel has another name.
    pub fn renamed(&self, server: &Server, old: &str, new: &str) {
        let record = self.change(server, old, std::mem::take);
        self.change(server, new, |r| *r = record);
        self.touch();
    }

    /// A channel that is not registered is gone, and its operators with it.
    pub fn forget(&self, server: &Server, folded: &str) {
        if self.records.lock().contains_key(folded) {
            self.change(server, folded, std::mem::take);
        }
    }

    /// `plugin`'s bot left a channel: it is not to come back by itself.
    pub fn left(&self, server: &Server, plugin: &str, folded: &str) {
        if self.was_brought_into(plugin, folded) {
            self.change(server, folded, |r| r.added.retain(|p| p != plugin));
        }
    }

    /// Whether `plugin`'s bot was brought into this channel.
    #[must_use]
    pub fn was_brought_into(&self, plugin: &str, folded: &str) -> bool {
        self.records
            .lock()
            .get(folded)
            .is_some_and(|r| r.added.iter().any(|p| p == plugin))
    }

    /// The channels `plugin`'s bot was brought into, folded.
    #[must_use]
    pub fn brought_into(&self, plugin: &str) -> Vec<String> {
        self.records
            .lock()
            .iter()
            .filter(|(_, r)| r.added.iter().any(|p| p == plugin))
            .map(|(folded, _)| folded.clone())
            .collect()
    }
}

/// Everybody with the umode `+B`.
fn all_bots(server: &Server) -> Vec<Seen> {
    let mut bots = server.remote_bots(|user, channels| Seen {
        uid: user.uid.clone(),
        nick: user.nick.clone(),
        mask: user.hostmask(),
        realname: user.realname.clone(),
        channels,
        plugin: None,
    });
    for user in server.clients_snapshot() {
        let mask = user.hostmask();
        // (Before the lock: see `Bots::offers`.)
        let plugin = server.bots.plugin_of(user.id);
        let d = user.data.lock();
        if d.bot && d.registered {
            bots.push(Seen {
                uid: server.local_uid(user.id),
                nick: d.nick.clone(),
                mask,
                realname: d.realname.clone(),
                channels: d.channels.clone(),
                plugin,
            });
        }
    }
    bots
}

/// The bots `user` is to know, by uid.
fn wanted(server: &Server, user: &ClientEntry) -> BTreeMap<String, Item> {
    let (nick, mine) = {
        let d = user.data.lock();
        if !d.registered {
            return BTreeMap::new();
        }
        (d.nick.clone(), d.channels.clone())
    };
    // In `+q` and `+a` channels nobody learns who is there.
    let shared: HashMap<&String, String> = mine
        .iter()
        .filter_map(|folded| {
            let channel = server.find_channel(folded)?;
            let hidden = crate::command::channel_hides_members(&channel);
            (!hidden).then(|| (folded, channel.data.lock().name.clone()))
        })
        .collect();
    let mut items = BTreeMap::new();
    for bot in server.bot_lists.index(server).iter() {
        let mut channels: Vec<String> = bot
            .channels
            .iter()
            .filter(|c| shared.contains_key(c))
            .cloned()
            .collect();
        channels.sort();
        let id = server.fold(&bot.nick);
        let list = bot.plugin.as_ref().and_then(|p| server.bots.list(p));
        // Anybody may write to it.
        let for_all = list.as_ref().is_some_and(|l| l.in_pm());
        if (channels.is_empty() && !for_all) || bot.nick == nick {
            continue;
        }
        let info = bot.plugin.is_some().then(|| {
            json!({
                "bot_id": id,
                "nick": bot.nick,
                "realname": bot.realname,
                "scope": if for_all { "server" } else { "channel" },
                "transport": "gateway",
                "status": "active",
                "online": true,
                "from_config": true,
                "channels": channels.iter().filter_map(|c| shared.get(c)).collect::<Vec<_>>(),
                "commands": list.as_ref().map_or_else(|| json!([]), |l| l.commands()),
            })
        });
        let info = info.filter(|info| info.to_string().len() <= MAX_INFO);
        let names = list.map(|l| {
            let mut names = l.names().join(",");
            if names.len() > MAX_NAMES {
                names.truncate(names[..=MAX_NAMES].rfind(',').unwrap_or(0));
            }
            names
        });
        let mut hash = DefaultHasher::new();
        (info.as_ref().map(ToString::to_string), &names, &channels).hash(&mut hash);
        let told = Told {
            id,
            nick: bot.nick.clone(),
            mask: bot.mask.clone(),
            hash: hash.finish(),
        };
        items.insert(
            bot.uid.clone(),
            Item {
                told,
                channels,
                info,
                names,
            },
        );
    }
    items
}

/// At most `limit` lines for a client that was told `shown`: what changed, and
/// all in the channel `again`. Also whether that is not everything: `shown`
/// has only what is in the lines, so the rest is found the next time.
fn changes(
    shown: &mut HashMap<String, Told>,
    items: &BTreeMap<String, Item>,
    again: Option<&str>,
    limit: usize,
) -> (Vec<Bytes>, bool) {
    let mut lines = Vec::new();
    let mut rest = false;
    shown.retain(|uid, told| {
        let item = items.get(uid);
        if item.is_some_and(|i| i.told.nick == told.nick) {
            // Forgotten, it comes as a new one.
            return !again.is_some_and(|a| item.is_some_and(|i| i.channels.iter().any(|c| c == a)));
        }
        if lines.len() >= limit {
            rest = true;
            return true;
        }
        lines.push(gone(told));
        false
    });
    for (uid, item) in items {
        let event = match shown.get(uid) {
            None => "add",
            Some(before) if before.nick != item.told.nick => continue,
            Some(before) if before.hash != item.told.hash => "update",
            Some(_) => continue,
        };
        if lines.len() >= limit {
            rest = true;
            break;
        }
        shown.insert(uid.clone(), item.told.clone());
        lines.push(item.line(event));
    }
    (lines, rest)
}

/// How many bots the connections of `user` that want the lists can be told of
/// now. The queue keeps room for everything else.
fn room(user: &Arc<ClientEntry>) -> usize {
    user.connections()
        .iter()
        .filter(|c| c.own_caps().admits(Cap::ChannelBots))
        .map(|c| (c.send_room() / 2).saturating_sub(1))
        .min()
        .unwrap_or(0)
        .min(AT_ONCE)
}

fn wants_lists(user: &Arc<ClientEntry>) -> bool {
    user.connections()
        .iter()
        .any(|c| c.own_caps().admits(Cap::ChannelBots))
}

/// Send `lines` as a list to the connections of `user`, but for `except`.
fn send(server: &Server, user: &Arc<ClientEntry>, lines: &[Bytes], except: Option<u64>) {
    if lines.is_empty() {
        return;
    }
    for conn in user.connections() {
        if Some(conn.id) == except || !conn.own_caps().admits(Cap::ChannelBots) {
            continue;
        }
        let reference = server.history.next_msgid();
        let batch = |words: &str| {
            Line::server(&server.info.name)
                .command("BATCH")
                .param(words)
        };
        let start = batch(&format!("+{reference}")).param(BATCH_TYPE);
        conn.send_direct(start.build());
        for line in lines {
            conn.send_direct(crate::session::prepend_tag(
                line,
                &format!("batch={reference}"),
            ));
        }
        conn.send_direct(batch(&format!("-{reference}")).build());
    }
}

/// Tell `user` what changed. If there is more to tell, how much was told.
pub(crate) fn update(server: &Server, user: &Arc<ClientEntry>) -> Option<usize> {
    if !wants_lists(user) {
        return None;
    }
    let mut shown = user.bots_shown.lock();
    let (lines, rest) = changes(&mut shown, &wanted(server, user), None, room(user));
    send(server, user, &lines, None);
    if rest {
        server.bot_lists.wake.notify_one();
    }
    rest.then_some(lines.len())
}

/// Send this connection the bots of a channel its user just joined, or all it
/// is to know with `None`.
pub fn show(session: &Session, channel: Option<&str>) {
    let (server, user) = (&session.server, &session.entry);
    if !wants_lists(user) {
        return;
    }
    server.bot_lists.start(server);
    let mut shown = user.bots_shown.lock();
    let items = wanted(server, user);
    let room = room(user);
    // All at once if it fits. Otherwise it comes in parts, for the user's
    // other connections once more.
    let whole = channel.is_none() && items.len() <= room;
    if channel.is_none() && !whole {
        shown.clear();
    }
    let (lines, rest) = changes(&mut shown, &items, channel, room);
    if rest {
        server.bot_lists.wake.notify_one();
    }
    send(server, user, &lines, Some(session.conn.id));
    let own: Vec<Bytes> = if whole {
        items.values().map(|item| item.line("add")).collect()
    } else {
        lines
    };
    if own.is_empty() || !session.caps().admits(Cap::ChannelBots) {
        return;
    }
    session.open_reply_batch(BATCH_TYPE, &[]);
    for line in own {
        session.send_bytes(line);
    }
    session.close_reply_batch();
}

/// A standard reply about `CHANNEL … BOT` to somebody who does not wait for it.
pub fn reply(
    server: &Server,
    to: &Arc<ClientEntry>,
    kind: &str,
    code: &str,
    context: &[&str],
    text: &str,
) {
    for conn in to.connections() {
        let mut line = Line::server(&server.info.name);
        if conn.own_caps().has(Cap::StandardReplies) {
            line = line.command(kind).param("CHANNEL").param(code);
            for word in context {
                line = line.param(word);
            }
            line = line.trailing(text);
        } else {
            let words = context.join(" ");
            line = line
                .command("NOTICE")
                .param(&conn.nick())
                .trailing(&format!("CHANNEL {code} {words}: {text}"));
        }
        conn.send_direct(line.fit().build());
    }
}

/// Whether `user` may decide about the bots of `channel`.
pub(crate) fn may_manage(server: &Server, user: &ClientEntry, channel: &ChannelEntry) -> bool {
    let member = channel.data.lock().members.get(&user.id).map(|m| m.prefix);
    member.is_some_and(|prefix| prefix.op)
        || (server.client_by_id(user.id).is_some()
            && server.client_may(user, crate::oper::Privilege::Accounts))
}

/// Bring `plugin`'s bot, whose session this is, into `channel`, or take it out
/// again. `asker` is told how it went. Some time may have passed since they
/// wanted it, and what keeps others out does not keep the bot out: whether they
/// may is decided now.
pub(crate) fn fetch(
    bot: &mut Session,
    plugin: &str,
    channel: &Arc<ChannelEntry>,
    asker: &Arc<ClientEntry>,
    bring: bool,
) {
    let server = bot.server.clone();
    let name = channel.data.lock().name.clone();
    let folded = server.fold(&name);
    let nick = bot.entry.nick();
    let words = [name.as_str(), &nick];
    let same = server
        .find_channel(&folded)
        .is_some_and(|now| Arc::ptr_eq(&now, channel));
    if !same || !may_manage(&server, asker, channel) {
        let text = "Only operators of the channel can do this";
        reply(&server, asker, "FAIL", "OPERATOR_REQUIRED", &words, text);
        return;
    }
    // (The channel may have another name.)
    let mut offers = server.bots.offers(&server).into_iter();
    if bring && !offers.any(|o| o.plugin == plugin && o.is_for(&folded, &server)) {
        let text = "There is no such bot for this channel";
        reply(&server, asker, "FAIL", "BOT_NOT_OFFERED", &words, text);
        return;
    }
    let channel = name.as_str();
    let there = |bot: &Session| bot.entry.data.lock().channels.contains(&folded);
    if bring {
        bot.join_channel(channel, None, true);
    } else {
        bot.part_one(channel, Some("Removed by a channel operator"));
    }
    if there(bot) != bring {
        let (code, text) = if bring {
            (
                "BOT_NOT_ADDED",
                "The bot is in too many channels, or a plugin keeps it out",
            )
        } else {
            ("BOT_NOT_REMOVED", "A plugin keeps the bot there")
        };
        reply(&server, asker, "FAIL", code, &words, text);
        return;
    }
    let by = asker.nick();
    if !bring {
        // The bot's task sees that it left, and forgets the channel.
        tracing::info!(event = "channel.bot_removed", %channel, %nick, %by, "bot removed from a channel");
        reply(
            &server,
            asker,
            "NOTE",
            "BOT_REMOVED",
            &words,
            "The bot left",
        );
        return;
    }
    let request = server.bot_lists.change(&server, &folded, |r| r.add(plugin));
    tracing::info!(event = "channel.bot_added", %channel, %nick, %by, "bot brought into a channel");
    let text = "The bot is in the channel now";
    reply(&server, asker, "NOTE", "BOT_ADDED", &words, text);
    if let Some(other) = request.and_then(|r| requester(&server, &folded, &r))
        && other.id != asker.id
    {
        reply(&server, &other, "NOTE", "BOT_ADDED", &words, text);
    }
}

/// Who sent a request, if they are still in the channel under that nick.
pub fn requester(server: &Server, folded: &str, request: &Request) -> Option<Arc<ClientEntry>> {
    server
        .find_client(&server.fold(&request.by))
        .filter(|c| c.data.lock().channels.contains(folded))
}

/// Channels that are not registered and that `plugin`'s bot, once brought
/// there, shares with nobody but bots.
pub fn abandoned(server: &Server, plugin: &str) -> Vec<String> {
    let lists = &server.bot_lists;
    let brought = lists.brought_into(plugin);
    if brought.is_empty() {
        return Vec::new();
    }
    let bots: HashSet<String> = lists.index(server).iter().map(|b| b.uid.clone()).collect();
    brought
        .into_iter()
        .filter(|folded| !server.is_channel_registered(folded))
        .filter_map(|folded| {
            let channel = server.find_channel(&folded)?;
            let d = channel.data.lock();
            let local = d.members.keys().map(|id| server.local_uid(*id));
            let mut all = local.chain(d.remote_members.keys().cloned());
            all.all(|uid| bots.contains(&uid)).then(|| d.name.clone())
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn request(at: u64) -> Request {
        Request {
            plugin: "p".to_owned(),
            by: "bob".to_owned(),
            message: String::new(),
            at,
            denied: false,
        }
    }

    #[test]
    fn requests_end_after_a_week_and_can_be_repeated_a_day_after_a_refusal() {
        let mut record = Record::default();
        record.ask(request(1000)).unwrap();
        assert_eq!(
            record.ask(request(1000 + 7 * 86_400 - 1)),
            Err(NoRequest::Waiting)
        );
        let later = 1000 + 7 * 86_400;
        assert_eq!(record.deny("p", later), None);
        record.ask(request(later)).unwrap();
        assert_eq!(record.deny("p", later + 5).unwrap().by, "bob");
        assert_eq!(record.deny("p", later + 6), None);
        assert_eq!(
            record.ask(request(later + 5 + 3600)),
            Err(NoRequest::Denied(86_400 - 3600))
        );
        record.ask(request(later + 5 + 86_400)).unwrap();
        // An operator may bring it in after all.
        assert_eq!(record.add("p").unwrap().by, "bob");
        assert_eq!((record.added.len(), record.requests.len()), (1, 0));
    }

    #[test]
    fn a_client_is_told_what_is_different() {
        let item = |nick: &str, hash: u64, channel: &str| Item {
            told: Told {
                id: nick.to_owned(),
                nick: nick.to_owned(),
                mask: format!("{nick}!u@h"),
                hash,
            },
            channels: vec![channel.to_owned()],
            info: Some(json!({"nick": nick})),
            names: None,
        };
        let events = |lines: Vec<Bytes>| -> Vec<String> {
            lines
                .iter()
                .map(|line| {
                    let line = String::from_utf8_lossy(line);
                    let value = line.split("bot-info=").nth(1).unwrap();
                    let json = STANDARD.decode(value.split(' ').next().unwrap()).unwrap();
                    let info: serde_json::Value = serde_json::from_slice(&json).unwrap();
                    format!("{} {}", info["event"], info["nick"]).replace('"', "")
                })
                .collect()
        };
        let mut shown = HashMap::new();
        let mut items = BTreeMap::from([("1".to_owned(), item("a", 1, "#x"))]);
        items.insert("2".to_owned(), item("b", 1, "#y"));
        assert_eq!(
            events(changes(&mut shown, &items, None, 9).0),
            ["add a", "add b"]
        );
        assert!(changes(&mut shown, &items, None, 9).0.is_empty());
        assert_eq!(
            events(changes(&mut shown, &items, Some("#y"), 9).0),
            ["add b"]
        );
        items.insert("1".to_owned(), item("a", 2, "#x"));
        items.insert("2".to_owned(), item("c", 1, "#y"));
        assert_eq!(
            events(changes(&mut shown, &items, None, 9).0),
            ["remove b", "update a", "add c"]
        );
        assert_eq!(
            events(changes(&mut shown, &BTreeMap::new(), None, 9).0).len(),
            2
        );
        // What does not fit now comes the next time.
        let mut told = Vec::new();
        for left in [true, false] {
            let (lines, rest) = changes(&mut shown, &items, None, 1);
            assert_eq!((lines.len(), rest), (1, left));
            told.extend(events(lines));
        }
        assert_eq!(told, ["add a", "add c"]);
        items.remove("1");
        items.insert("2".to_owned(), item("d", 1, "#y"));
        for (left, event) in [(true, "remove"), (true, "remove"), (false, "add d")] {
            let (lines, rest) = changes(&mut shown, &items, None, 1);
            assert_eq!(rest, left);
            assert!(events(lines)[0].starts_with(event));
        }
    }
}
