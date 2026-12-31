//! Plugin-owned bot pseudo-clients (`[plugins.bots.<plugin>]`, `bot` grant).
//!
//! A bot is a real [`Session`] without a socket: its commands go through the
//! ordinary dispatcher (so JOIN, PRIVMSG, `+reply` threads, bot-mode
//! `+B`, flood and plugin policy all apply exactly as for a user), and the
//! lines the server would have written to its socket arrive in its mailbox
//! instead. From that mailbox the bot reports mentions and private messages
//! to its plugin (`ferrix_on_bot_message`), which answers with `bot_say`.
//! `ferrix_on_bot_status` tells the plugin when its bot comes and goes.
//!
//! A plugin can describe commands (`bot_commands`, `draft/bot-cmds`). The bot
//! then answers clients that ask for them, refuses calls that do not fit the
//! description, and hands the others to `ferrix_on_bot_command`.
//!
//! It can also show the steps of its work (`bot_workflow`, `draft/bot-tools`).
//! What users want of that work comes to `ferrix_on_bot_action`, if they may.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use ferrix_protocol::{Command, Message};
use serde_json::json;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::botcmds::{self, Call, Context, List, Rank, Refusal};
use crate::bottools::{self, Answer, Out, People, Person, Report, Signal, Workflows};
use crate::cap::Cap;
use crate::config::BotConfig;
use crate::deliver::SENDER_TAG;
use crate::session::Session;
use crate::state::{ClientEntry, Outbound, Server};

/// Most lines one `bot_say` may produce (after splitting).
const MAX_SAY_LINES: usize = 8;
/// Longest single line a bot sends (bytes, split on char boundaries).
const MAX_LINE_BYTES: usize = 400;
/// Somebody who asks for the commands again within this time gets no answer:
/// a list is much longer than the question.
const ASK_AGAIN: Duration = Duration::from_secs(3);
/// Most users remembered for [`ASK_AGAIN`].
const MAX_ASKED: usize = 256;
/// How often forgotten workflows are looked for.
const TIDY: Duration = Duration::from_secs(30);

/// A command from a plugin to its bot.
#[derive(Debug, Clone)]
pub enum BotCommand {
    /// Join a channel.
    Join(String),
    /// Leave a channel with a reason.
    Part(String, String),
    /// Send a message.
    Say {
        /// Channel or nick.
        target: String,
        /// Text; line breaks split it into several messages.
        text: String,
        /// `msgid` replied to (`+reply`, plus `+draft/reply` for older clients).
        reply_to: Option<String>,
        /// NOTICE instead of PRIVMSG.
        notice: bool,
        /// The channel a private message is about (`+draft/channel-context`).
        context: Option<String>,
        /// The workflow this ends, whether it failed, and the instance of the
        /// plugin that says so.
        workflow: Option<(String, bool, u64)>,
    },
    /// Report a workflow or a step of one.
    Workflow(Box<Report>),
    /// The description of its commands is a new one.
    CommandsChanged,
    /// The plugin was replaced: time for [`replaced`], if nothing else comes.
    Replaced,
    /// An operator of a channel wants it there, or no longer.
    Fetch {
        /// The channel; another one may have its name by then.
        channel: Arc<crate::state::ChannelEntry>,
        /// Who wants it, and is told how it went.
        asker: Arc<ClientEntry>,
        /// Bring it in, not take it out.
        bring: bool,
    },
}

/// A plugin's bot, and where channel operators may bring it.
#[derive(Debug, Clone)]
pub struct Offer {
    /// The plugin.
    pub plugin: String,
    /// The nick it has, or would like while it is away.
    pub nick: String,
    /// Its description.
    pub realname: String,
    /// Its connection.
    pub id: Option<u64>,
    /// Masks of channel names (`offered_in`).
    masks: Vec<String>,
}

impl Offer {
    /// Whether the operators of the channel may have it.
    #[must_use]
    pub fn is_for(&self, folded: &str, server: &Server) -> bool {
        self.masks
            .iter()
            .any(|mask| crate::mask::matches(&server.fold(mask), folded))
    }
}

/// What a plugin said about the commands of its bot.
#[derive(Debug, Default)]
struct Described {
    /// The instance of the plugin that counts. What an earlier one said comes
    /// too late.
    instance: u64,
    list: Option<Arc<List>>,
}

/// The running bots, by owning plugin.
#[derive(Debug, Default)]
pub struct Bots {
    handles: DashMap<String, (u64, mpsc::Sender<BotCommand>)>,
    /// The commands each plugin described. They outlast the bot's connection.
    lists: DashMap<String, Described>,
    /// What the operator of the server wrote about each, and the connection.
    known: DashMap<String, Known>,
    /// The last number given to a [`Known::run`].
    last_run: AtomicU64,
}

/// A bot, connected or on its way back.
#[derive(Debug)]
struct Known {
    config: BotConfig,
    /// Its connection.
    id: Option<u64>,
    /// Tells it from an earlier bot of the same plugin.
    run: u64,
    /// Wakes it while it waits to come back.
    stopped: Arc<Notify>,
    task: Option<JoinHandle<()>>,
}

/// How long to wait for a bot that is stopped.
const STOPPING: Duration = Duration::from_secs(5);

impl Bots {
    /// Queue a command for `plugin`'s bot. `false` if it has none (or its
    /// queue is full).
    pub fn send(&self, plugin: &str, command: BotCommand) -> bool {
        self.handles
            .get(plugin)
            .is_some_and(|handle| handle.1.try_send(command).is_ok())
    }

    /// The instance of `plugin` that counts, as far as its bot is concerned.
    fn instance(&self, plugin: &str) -> u64 {
        self.lists.get(plugin).map_or(0, |known| known.instance)
    }

    /// The `instance` of `plugin` describes its bot's commands. Its channels
    /// hear of it if they are other ones than before. Nothing happens if there
    /// is a later instance.
    pub fn describe(&self, plugin: &str, instance: u64, list: List) {
        let list = Some(Arc::new(list));
        let changed = {
            let mut known = self.lists.entry(plugin.to_owned()).or_default();
            if instance < known.instance {
                return;
            }
            known.instance = instance;
            std::mem::replace(&mut known.list, list.clone()) != list
        };
        if changed {
            self.send(plugin, BotCommand::CommandsChanged);
        }
    }

    /// The commands `plugin` described.
    #[must_use]
    pub fn list(&self, plugin: &str) -> Option<Arc<List>> {
        self.described(plugin).map(|(_, list)| list)
    }

    /// The same, with the instance of the plugin that described them.
    fn described(&self, plugin: &str) -> Option<(u64, Arc<List>)> {
        let known = self.lists.get(plugin)?;
        Some((known.instance, known.list.clone()?))
    }

    /// Only `instance` of `plugin` and later ones count from here on: forget
    /// the commands an earlier one described.
    pub(crate) fn retire(&self, plugin: &str, instance: u64) {
        let gone = {
            let mut known = self.lists.entry(plugin.to_owned()).or_default();
            if instance <= known.instance {
                return;
            }
            known.instance = instance;
            known.list.take()
        };
        if gone.is_some() {
            self.send(plugin, BotCommand::CommandsChanged);
        }
    }

    /// What the bot of `plugin` was started with.
    pub(crate) fn config(&self, plugin: &str) -> Option<BotConfig> {
        self.known.get(plugin).map(|k| k.config.clone())
    }

    /// The nick of `plugin`'s bot, if it is connected.
    pub(crate) fn nick(&self, server: &Server, plugin: &str) -> Option<String> {
        let id = self.known.get(plugin)?.id?;
        server.client_by_id(id).map(|c| c.nick())
    }

    /// Disconnect the bot of `plugin` for good, and wait until it is gone.
    pub(crate) async fn stop(&self, plugin: &str) {
        // In this order: a bot that comes back looks here before it takes
        // commands again.
        let Some((_, known)) = self.known.remove(plugin) else {
            return;
        };
        self.handles.remove(plugin);
        known.stopped.notify_one();
        if let Some(task) = known.task
            && tokio::time::timeout(STOPPING, task).await.is_err()
        {
            warn!(%plugin, "the bot of the plugin takes long to disconnect");
        }
    }

    /// Whether the bot `run` of `plugin` was not stopped, and what changes
    /// for it then.
    fn update(&self, plugin: &str, run: u64, change: impl FnOnce(&mut Known)) -> bool {
        match self.known.get_mut(plugin) {
            Some(mut known) if known.run == run => {
                change(&mut known);
                true
            }
            _ => false,
        }
    }

    /// The plugin whose bot is the client `id`.
    #[must_use]
    pub fn plugin_of(&self, id: u64) -> Option<String> {
        self.known
            .iter()
            .find(|k| k.id == Some(id))
            .map(|k| k.key().clone())
    }

    /// All bots of plugins, by nick.
    #[must_use]
    pub fn offers(&self, server: &Server) -> Vec<Offer> {
        // The lock of the map is not held while a client is looked at: others
        // look here with a client locked.
        let mut offers: Vec<Offer> = self
            .known
            .iter()
            .map(|k| {
                let Known { config, id, .. } = k.value();
                Offer {
                    plugin: k.key().clone(),
                    nick: config.nick.clone(),
                    realname: config.realname.clone(),
                    id: *id,
                    masks: config.offered_in.clone(),
                }
            })
            .collect();
        for offer in &mut offers {
            if let Some(client) = offer.id.and_then(|id| server.client_by_id(id)) {
                offer.nick = client.nick();
            }
        }
        offers.sort_by(|a, b| a.nick.cmp(&b.nick));
        offers
    }

    /// Whether `plugin`'s bot is there.
    #[must_use]
    pub fn is_up(&self, plugin: &str) -> bool {
        self.handles.contains_key(plugin)
    }

    /// Plugins that currently run a bot.
    #[must_use]
    pub fn owners(&self) -> Vec<String> {
        self.handles.iter().map(|r| r.key().clone()).collect()
    }
}

/// Feed one raw command line through the bot's session.
fn run(session: &mut Session, line: &str) {
    if let Ok(message) = Message::parse(line.as_bytes()) {
        crate::command::dispatch(session, &message);
    }
}

/// Pause before a bot that was disconnected comes back, doubled each time.
const FIRST_RETURN: Duration = Duration::from_secs(2);
/// Longest pause between two attempts.
const LAST_RETURN: Duration = Duration::from_secs(300);
/// A bot that stayed this long starts over with [`FIRST_RETURN`].
const SETTLED: Duration = Duration::from_secs(600);

/// Start `plugin`'s bot with `config`. It runs on its own task and, unless
/// `reconnect` is off, comes back when it was disconnected: after a growing
/// pause, to its configured channels and those it was in. A ban on it keeps
/// it out like any user, until the ban ends.
pub fn spawn(server: &Arc<Server>, plugin: &str, config: &BotConfig) {
    let (tx, mut commands) = mpsc::channel(64);
    let run = server.bots.last_run.fetch_add(1, Ordering::Relaxed) + 1;
    let stopped = Arc::new(Notify::new());
    server.bots.known.insert(
        plugin.to_owned(),
        Known {
            config: config.clone(),
            id: None,
            run,
            stopped: stopped.clone(),
            task: None,
        },
    );
    server.bots.handles.insert(plugin.to_owned(), (run, tx));
    let bots_of = server.clone();
    let owner = plugin.to_owned();
    let server = server.clone();
    let plugin = plugin.to_owned();
    let mut config = config.clone();
    let home = config.channels.clone();
    let mut was_in = HashMap::new();
    let task = tokio::spawn(async move {
        let mut pause = FIRST_RETURN;
        loop {
            let started = Instant::now();
            let end = bot_task(&server, &plugin, run, &config, commands).await;
            // From here on, commands are refused.
            server
                .bots
                .handles
                .remove_if(&plugin, |_, handle| handle.0 == run);
            let wanted = server.bots.update(&plugin, run, |known| known.id = None);
            if end.registered {
                was_in = end.channels;
                tell(&server, &plugin, &end.nick, Some(&end.reason));
            }
            if !wanted || !config.reconnect || server.is_draining() {
                return;
            }
            if started.elapsed() >= SETTLED {
                pause = FIRST_RETURN;
            }
            tokio::select! {
                () = tokio::time::sleep(pause) => {}
                () = stopped.notified() => return,
            }
            pause = (pause * 2).min(LAST_RETURN);
            if server.is_draining() {
                return;
            }
            config.channels.clone_from(&home);
            for (folded, channel) in &was_in {
                // If a channel it was brought into has ended meanwhile, that
                // is over: it does not make a new one of that name.
                let over = channel.brought && !server.bot_lists.was_brought_into(&plugin, folded);
                if !over && !home.contains(&channel.name) {
                    config.channels.push(channel.name.clone());
                }
            }
            let (tx, rx) = mpsc::channel(64);
            let wanted = server.bots.update(&plugin, run, |_| {
                server.bots.handles.insert(plugin.clone(), (run, tx));
            });
            if !wanted {
                return;
            }
            commands = rx;
        }
    });
    bots_of
        .bots
        .update(&owner, run, |known| known.task = Some(task));
}

/// Tell the plugin that its bot came (`gone` is `None`) or went.
pub(crate) fn tell(server: &Arc<Server>, plugin: &str, nick: &str, gone: Option<&str>) {
    if let Some(plugins) = server.plugins() {
        let event = json!({"nick": nick, "connected": gone.is_none(), "reason": gone});
        let outcome = plugins.on_bot_status(plugin, &event.to_string());
        server.apply_plugin_actions(outcome.actions);
    }
}

/// How a bot's session ended.
struct End {
    /// Whether it had come up at all.
    registered: bool,
    nick: String,
    reason: String,
    /// The channels it was in, by folded name.
    channels: HashMap<String, Joined>,
}

async fn bot_task(
    server: &Arc<Server>,
    plugin: &str,
    run_id: u64,
    config: &BotConfig,
    mut commands: mpsc::Receiver<BotCommand>,
) -> End {
    let id = server.alloc_id();
    let (entry, mut mailbox) = ClientEntry::new(id, "127.0.0.1".to_owned(), 4096);
    {
        let mut d = entry.data.lock();
        d.secure = true;
        d.of_server = true;
        d.host = format!("bot.{}", server.info.name);
    }
    let peer: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut session = Session::new(server.clone(), entry.clone(), peer, None);
    session.internal = true;
    run(
        &mut session,
        "CAP REQ :message-tags server-time account-tag batch draft/bot-cmds draft/bot-tools",
    );
    let mut nick = config.nick.clone();
    for _ in 0..4 {
        run(&mut session, &format!("NICK {nick}"));
        if server.fold(&entry.nick()) == server.fold(&nick) {
            break;
        }
        nick.push('_');
    }
    run(&mut session, &format!("USER bot 0 * :{}", config.realname));
    // Only here: a client cannot ask for it.
    let mut caps = entry.own_caps();
    caps.insert(Cap::SenderId);
    entry.set_caps(caps);
    run(&mut session, "CAP END");
    if !session.registered {
        let reason = session
            .quit
            .take()
            .unwrap_or_else(|| "Bot registration failed".to_owned());
        warn!(%plugin, nick = %config.nick, %reason, "plugin bot failed to register");
        server.disconnect(&entry, &reason);
        return End {
            registered: false,
            nick: config.nick.clone(),
            reason,
            channels: HashMap::new(),
        };
    }
    let nick = entry.nick();
    server
        .bots
        .update(plugin, run_id, |known| known.id = Some(entry.id));
    run(&mut session, &format!("MODE {nick} +B"));
    // The channels whose operators wanted it first: what keeps others out does
    // not keep it out there.
    let brought = server.bot_lists.brought_into(plugin);
    for folded in brought {
        if config
            .offered_in
            .iter()
            .any(|mask| crate::mask::matches(&server.fold(mask), &folded))
        {
            let name = server
                .channel_registration(&folded)
                .map_or(folded, |r| r.name);
            session.join_channel(&name, None, true);
        }
    }
    for channel in &config.channels {
        run(&mut session, &format!("JOIN {channel}"));
    }
    let mut channels = HashMap::new();
    note_channels(server, plugin, &entry, &mut channels);
    info!(event = "plugin.bot_up", %plugin, %nick, "plugin bot connected");
    tell(server, plugin, &nick, None);
    let mut asked = HashMap::new();
    let mut workflows = Workflows::default();
    let mut tidy = tokio::time::interval(TIDY);
    tidy.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let reason = loop {
        tokio::select! {
            () = entry.kill.notified() => {
                break entry.take_kill_reason().unwrap_or_else(|| "Killed".to_owned());
            }
            command = commands.recv() => {
                let Some(command) = command else { break "Plugin unloaded".to_owned() };
                if matches!(command, BotCommand::CommandsChanged) {
                    // Who was told that the list changed may ask at once.
                    asked.clear();
                }
                execute(&mut session, plugin, &mut workflows, command);
            }
            _ = tidy.tick() => {
                for (target, value) in workflows.expire(Instant::now(), &**server) {
                    run(&mut session, &format!("@{}={value} TAGMSG {target}", bottools::TAG));
                }
                for channel in crate::botlist::abandoned(server, plugin) {
                    run(&mut session, &format!("PART {channel} :Nobody is here"));
                }
            }
            line = mailbox.recv() => {
                let Some(line) = line else { break "Mailbox closed".to_owned() };
                let bytes = match line {
                    Outbound::Line(bytes) | Outbound::Close(bytes) => bytes,
                };
                for (instance, payload) in signals(&session, &mut workflows, &bytes) {
                    if let Some(plugins) = server.plugins() {
                        let outcome = plugins.on_bot_action(plugin, instance, &payload);
                        server.apply_plugin_actions(outcome.actions);
                    }
                }
                let called = calls(&mut session, plugin, &bytes, &mut asked, &mut workflows);
                for call in called {
                    let Some(plugins) = server.plugins() else {
                        continue;
                    };
                    match plugins.on_bot_command(plugin, call.instance, &call.payload) {
                        Some(outcome) => server.apply_plugin_actions(outcome.actions),
                        None => refuse_late(&mut session, &call.caller, &call.tags),
                    }
                }
                for payload in addressed_payloads(&bytes, &entry.nick(), &mut workflows) {
                    if let Some(plugins) = server.plugins() {
                        let outcome = plugins.on_bot_message(plugin, &payload);
                        server.apply_plugin_actions(outcome.actions);
                    }
                }
            }
        }
        if let Some(reason) = session.quit.take() {
            break reason;
        }
        note_channels(server, plugin, &entry, &mut channels);
    };
    // It may have been kicked right before the end.
    note_channels(server, plugin, &entry, &mut channels);
    info!(event = "plugin.bot_down", %plugin, %reason, "plugin bot disconnected");
    let nick = entry.nick();
    server.teardown_user(&entry, &reason);
    End {
        registered: true,
        nick,
        reason,
        channels,
    }
}

/// A channel the bot is in.
struct Joined {
    name: String,
    /// It was brought there (see [`crate::botlist`]).
    brought: bool,
}

/// Note the `channels` the bot is in (by folded name), or was in when
/// it was disconnected. Where it left or was kicked since the last time, it
/// does not go again by itself.
fn note_channels(
    server: &Server,
    plugin: &str,
    entry: &ClientEntry,
    channels: &mut HashMap<String, Joined>,
) {
    let now = {
        let d = entry.data.lock();
        d.gone_from.as_ref().unwrap_or(&d.channels).clone()
    };
    channels.retain(|folded, _| {
        let there = now.contains(folded);
        if !there {
            server.bot_lists.left(server, plugin, folded);
        }
        there
    });
    for folded in now {
        let brought = server.bot_lists.was_brought_into(plugin, &folded);
        let channel = channels.entry(folded).or_insert_with_key(|folded| Joined {
            name: server
                .find_channel(folded)
                .map_or_else(|| folded.clone(), |c| c.data.lock().name.clone()),
            brought,
        });
        channel.brought |= brought;
    }
}

/// End the workflows that an instance of the plugin before `instance` started:
/// it is gone, and its successor knows nothing of them.
fn replaced(session: &mut Session, workflows: &mut Workflows, instance: u64) {
    let server = session.server.clone();
    for (target, value) in workflows.replaced(instance, &*server) {
        run(
            session,
            &format!("@{}={value} TAGMSG {target}", bottools::TAG),
        );
    }
}

fn execute(session: &mut Session, plugin: &str, workflows: &mut Workflows, command: BotCommand) {
    let mut instance = session.server.bots.instance(plugin);
    if let BotCommand::Workflow(report) = &command {
        // The new instance can be faster than the news of it.
        instance = instance.max(report.instance);
    }
    replaced(session, workflows, instance);
    match command {
        BotCommand::Join(channel) => run(session, &format!("JOIN {channel}")),
        BotCommand::Part(channel, reason) => run(session, &format!("PART {channel} :{reason}")),
        BotCommand::Say {
            target,
            text,
            reply_to,
            notice,
            context,
            workflow,
        } => {
            let verb = if notice { "NOTICE" } else { "PRIVMSG" };
            let tag = answer_tags(reply_to.as_deref(), context.as_deref());
            let lines = split_lines(&text);
            let ends = workflow
                .filter(|_| !lines.is_empty())
                .and_then(|(id, failed, instance)| {
                    workflows.answered(&id, &target, failed, instance, &*session.server)
                });
            let (target, mut first, mut lost) = match ends {
                None => (target, None, None),
                Some(Answer::Ends {
                    target,
                    value,
                    lost,
                }) => (target, Some(value), Some(lost)),
                Some(Answer::Late(target)) => (target, None, None),
                Some(Answer::Gone) => {
                    warn!(%plugin, "ferrix.bot_say: the user the workflow was for is not there");
                    return;
                }
            };
            for line in lines {
                let tag = match &first {
                    None => tag.clone(),
                    Some(value) => {
                        let ours = format!("{}={value}", bottools::TAG);
                        match tag.trim_end().strip_prefix('@') {
                            Some(tags) => format!("@{ours};{tags} "),
                            None => format!("@{ours} "),
                        }
                    }
                };
                let before = session.messages_accepted;
                run(session, &format!("{tag}{verb} {target} :{line}"));
                if session.messages_accepted != before {
                    (first, lost) = (None, None);
                }
            }
            // No line got through: the workflow is over all the same.
            if let Some(value) = lost {
                run(
                    session,
                    &format!("@{}={value} TAGMSG {target}", bottools::TAG),
                );
            }
        }
        BotCommand::Workflow(report) => {
            let server = session.server.clone();
            match workflows.report(&report, &*server, || server.history.next_msgid()) {
                Ok((target, out)) => {
                    for out in out {
                        send_step(session, &target, out);
                    }
                }
                Err(problem) => warn!(%plugin, "ferrix.bot_workflow: {problem}"),
            }
        }
        BotCommand::Fetch {
            channel,
            asker,
            bring,
        } => crate::botlist::fetch(session, plugin, &channel, &asker, bring),
        // (See above.)
        BotCommand::Replaced => {}
        BotCommand::CommandsChanged => {
            session.server.bot_lists.touch();
            let channels = session.entry.data.lock().channels.clone();
            for folded in &channels {
                if let Some(channel) = session.server.find_channel(folded) {
                    let name = channel.data.lock().name.clone();
                    run(session, &format!("@{} TAGMSG {name}", botcmds::CHANGED_TAG));
                }
            }
        }
    }
}

/// The tags of an answer to the message `reply_to` about the channel
/// `context`, under the ratified and the draft names.
fn answer_tags(reply_to: Option<&str>, context: Option<&str>) -> String {
    let mut tags = Vec::new();
    if let Some(id) = reply_to {
        tags.push(format!("+reply={id};+draft/reply={id}"));
    }
    if let Some(channel) = context {
        let channel = ferrix_protocol::tags::escape_value(channel);
        tags.push(format!(
            "+channel-context={channel};+draft/channel-context={channel}"
        ));
    }
    if tags.is_empty() {
        String::new()
    } else {
        format!("@{} ", tags.join(";"))
    }
}

/// A call of a command, checked against what the plugin described.
struct Called {
    /// The instance that described it.
    instance: u64,
    /// The event for the plugin.
    payload: String,
    /// The caller's UID, and the tags of an answer to them.
    caller: String,
    tags: String,
}

/// Tell the caller `from` why their call does not reach the plugin.
fn refuse(session: &mut Session, from: &str, tags: &str, refusal: &Refusal) {
    let tags = tags.trim_start_matches('@').trim_end();
    run(
        session,
        &format!(
            "@{}={};{tags} NOTICE {from} :{}",
            botcmds::ERROR_TAG,
            refusal.code,
            refusal.text
        ),
    );
}

/// Tell the `caller` of a command that it has changed since it was checked.
/// The call may have waited for the new instance: the nick they had may be
/// somebody else's by now, and they may be gone.
fn refuse_late(session: &mut Session, caller: &str, tags: &str) {
    if let Some(nick) = session.server.nick_of_uid(caller) {
        refuse(
            session,
            &nick,
            tags,
            &Refusal {
                code: "INVALID_COMMAND",
                text: "The bot's commands have just changed; try again".to_owned(),
            },
        );
    }
}

/// Look for `draft/bot-cmds` tags in a queue entry: answer who asks for the
/// commands and who calls one wrongly, and return the other calls, which are
/// for the plugin.
fn calls(
    session: &mut Session,
    plugin: &str,
    bytes: &[u8],
    asked: &mut HashMap<String, Instant>,
    workflows: &mut Workflows,
) -> Vec<Called> {
    let server = session.server.clone();
    let Some((instance, list)) = server.bots.described(plugin) else {
        return Vec::new();
    };
    let mut events = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r\n").unwrap_or(line);
        // Every message in the bot's channels comes by here.
        if !line.starts_with(b"@") {
            continue;
        }
        let Ok(message) = Message::parse(line) else {
            continue;
        };
        let Command::Named(verb) = message.command else {
            continue;
        };
        let (Some(source), Some(target)) = (message.source.as_ref(), message.params.first()) else {
            continue;
        };
        let nick = session.entry.nick();
        if !verb.eq_ignore_ascii_case("TAGMSG") || server.fold(source.name) == server.fold(&nick) {
            continue;
        }
        // Whoever it was may have another nick by now, or be gone. (Nobody
        // can be told anything in an anonymous channel.)
        let Some(person) = sender(&message) else {
            continue;
        };
        let Some(from) = server.nick_of_uid(&person.uid) else {
            continue;
        };
        if message.tag(botcmds::QUERY_TAG).is_some() {
            if may_ask(asked, person.uid) {
                send_list(session, &list, &from);
            }
            continue;
        }
        let Some(call) = message
            .tag(botcmds::CALL_TAG)
            .flatten()
            .and_then(|value| Call::decode(value))
        else {
            continue;
        };
        let (_, place) = crate::command::split_status(&server, target);
        let (context, channel) = if server.is_channel(place) {
            // Everybody sees it: it is for this bot if it names it, or a
            // command only this bot may have.
            let named = call
                .bot
                .as_ref()
                .map(|b| server.fold(b) == server.fold(&nick));
            if named == Some(false) || (named.is_none() && !list.has(&call.name)) {
                continue;
            }
            (Context::Public, Some(place))
        } else {
            match call.channel.as_deref() {
                Some(channel) => (Context::Private, Some(channel)),
                None => (Context::Pm, None),
            }
        };
        let caller = Caller::find(&server, &person, channel, session.entry.id);
        let checked = if channel.is_some() && caller.channel.is_none() {
            Err(Refusal {
                code: "BAD_CONTEXT",
                text: "You and the bot have to be in that channel".to_owned(),
            })
        } else {
            list.check(&call, context, caller.rank, person.account.is_some())
        };
        let msgid = message.tag("msgid").flatten().map(|v| v.to_string());
        let tags = answer_tags(msgid.as_deref(), caller.channel.as_deref());
        match checked {
            Ok(options) => {
                events.push(Called {
                    instance,
                    payload: json!({
                        "source": from,
                        "account": person.account,
                        "context": context.name(),
                        "channel": caller.channel,
                        "command": call.name.to_ascii_lowercase(),
                        "options": options,
                        "msgid": msgid,
                    })
                    .to_string(),
                    caller: person.uid.clone(),
                    tags,
                });
                if let Some(msgid) = msgid {
                    workflows.asked(&msgid, &from, person);
                }
            }
            Err(refusal) => refuse(session, &from, &tags, &refusal),
        }
    }
    events
}

impl People for Server {
    fn id_of(&self, target: &str) -> Result<Option<String>, &'static str> {
        if self.is_channel(crate::command::split_status(self, target).1) {
            return Ok(None);
        }
        let folded = self.fold(target);
        if let Some(client) = self.find_client(&folded) {
            return Ok(Some(self.local_uid(client.id)));
        }
        let remote = self.find_remote_user(&folded);
        Ok(Some(remote.ok_or("nobody has the nick in target")?.uid))
    }

    fn nick_of(&self, uid: &str) -> Option<String> {
        self.nick_of_uid(uid)
    }

    fn channel_of(&self, target: &str) -> Option<bottools::Channel> {
        let (_, name) = crate::command::split_status(self, target);
        let prefix = target.strip_suffix(name).unwrap_or_default();
        let channel = self.find_channel(&self.fold(name))?;
        Some((prefix.to_owned(), Arc::downgrade(&channel)))
    }

    fn name_of(&self, (prefix, channel): &bottools::Channel) -> Option<String> {
        let channel = channel.upgrade()?;
        let name = channel.data.lock().name.clone();
        // Not one that is gone and has a successor of the same name.
        let now = self.find_channel(&self.fold(&name))?;
        Arc::ptr_eq(&now, &channel).then(|| format!("{prefix}{name}"))
    }
}

/// Send a report about a workflow to `target`.
fn send_step(session: &mut Session, target: &str, out: Out) {
    let tag = bottools::TAG;
    match out {
        Out::One(value) => run(session, &format!("@{tag}={value} TAGMSG {target}")),
        Out::Stream(wid, sid, values) => {
            run(
                session,
                &format!("BATCH +steps {} {wid} {sid}", bottools::STREAM_BATCH),
            );
            send_batched(session, "steps", tag, &values, target);
        }
    }
}

/// Send `values` of `tag` in the open batch `name`, and close it.
fn send_batched(session: &mut Session, name: &str, tag: &str, values: &[String], target: &str) {
    for value in values {
        let line = format!("@batch={name};{tag}={value} TAGMSG {target}");
        if let Ok(message) = Message::parse(line.as_bytes()) {
            session.try_multiline_accumulate(&message);
        }
    }
    run(session, &format!("BATCH -{name}"));
}

/// Who sent `message`, as the server knew it then: by the time the bot reads
/// it, the nick can be somebody else's. `None` for a server, a service, or an
/// anonymous channel.
fn sender(message: &Message<'_>) -> Option<Person> {
    let tag = |name| message.tag(name).flatten().map(|v| v.to_string());
    Some(Person {
        uid: tag(SENDER_TAG)?,
        account: tag("account"),
    })
}

/// Look for signals to this bot in a queue entry: events for the plugin of
/// those that are allowed, each with the instance it is for. The others get no
/// answer.
fn signals(session: &Session, workflows: &mut Workflows, bytes: &[u8]) -> Vec<(u64, String)> {
    let server = &session.server;
    let nick = session.entry.nick();
    let mut events = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r\n").unwrap_or(line);
        if !line.starts_with(b"@") {
            continue;
        }
        let Ok(message) = Message::parse(line) else {
            continue;
        };
        let (Command::Named("TAGMSG"), Some(target)) = (message.command, message.params.first())
        else {
            continue;
        };
        if server.fold(target) != server.fold(&nick) {
            continue;
        }
        let Some(signal) = message
            .tag(bottools::TAG)
            .flatten()
            .and_then(|value| Signal::decode(value))
        else {
            continue;
        };
        let Some(place) = workflows.place(&signal, &**server) else {
            continue;
        };
        let place = crate::command::split_status(server, place).1.to_owned();
        let Some(person) = sender(&message) else {
            continue;
        };
        let caller = Caller::find(server, &person, Some(&place), session.entry.id);
        let operator = caller.rank == Some(Rank::Op);
        // The nick this user has now.
        let Some(from) = server.nick_of_uid(&person.uid) else {
            continue;
        };
        if let Some((instance, event)) = workflows.signal(&signal, &from, &person, operator) {
            events.push((instance, event.to_string()));
        }
    }
    events
}

/// Whether `who` gets an answer now (see [`ASK_AGAIN`]).
fn may_ask(asked: &mut HashMap<String, Instant>, who: String) -> bool {
    let now = Instant::now();
    asked.retain(|_, at| now.duration_since(*at) < ASK_AGAIN);
    if asked.len() >= MAX_ASKED || asked.contains_key(&who) {
        return false;
    }
    asked.insert(who, now);
    true
}

/// Send `list` to `nick`, in a batch if it does not fit into one message.
fn send_list(session: &mut Session, list: &List, nick: &str) {
    let pieces = list.pieces();
    let tag = botcmds::LIST_TAG;
    if let [piece] = pieces.as_slice() {
        run(session, &format!("@{tag}={piece} TAGMSG {nick}"));
        return;
    }
    let kind = botcmds::BATCH_TYPE;
    run(session, &format!("BATCH +list {kind} {nick}"));
    send_batched(session, "list", tag, &pieces, nick);
}

/// Where somebody is when they call a command or steer a workflow.
#[derive(Debug, Default)]
struct Caller {
    /// The channel's name, if both the caller and the bot are in it.
    channel: Option<String>,
    rank: Option<Rank>,
}

impl Caller {
    fn find(server: &Server, person: &Person, channel: Option<&str>, bot: u64) -> Self {
        let mut caller = Caller::default();
        let Some(channel) = channel.and_then(|name| server.find_channel(&server.fold(name))) else {
            return caller;
        };
        let local = server.client_by_uid(&person.uid);
        let data = channel.data.lock();
        let prefix = match &local {
            Some(client) => data.members.get(&client.id).map(|m| m.prefix),
            None => data.remote_members.get(&person.uid).map(|m| m.prefix),
        };
        if let Some(prefix) = prefix.filter(|_| data.members.contains_key(&bot)) {
            caller.channel = Some(data.name.clone());
            caller.rank = if prefix.op {
                Some(Rank::Op)
            } else {
                prefix.voice.then_some(Rank::Voice)
            };
        }
        caller
    }
}

/// Split bot text into sendable lines: on line breaks, then at
/// `MAX_LINE_BYTES` on char boundaries; empty lines dropped, at most
/// `MAX_SAY_LINES` (the last one marked as truncated).
fn split_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim_end();
        while !rest.is_empty() {
            let mut cut = rest.len().min(MAX_LINE_BYTES);
            while !rest.is_char_boundary(cut) {
                cut -= 1;
            }
            out.push(rest[..cut].to_owned());
            rest = &rest[cut..];
        }
    }
    if out.len() > MAX_SAY_LINES {
        out.truncate(MAX_SAY_LINES);
        if let Some(last) = out.last_mut() {
            last.push_str(" […]");
        }
    }
    out
}

/// The payloads of the lines in a queue entry addressed to the bot `nick`
/// (see [`addressed_to_bot`]). An entry can hold several lines: a multiline
/// message from a linked server comes as one.
///
/// A workflow the plugin starts for one of them is of who sent it.
fn addressed_payloads(bytes: &[u8], nick: &str, workflows: &mut Workflows) -> Vec<String> {
    let mut payloads = Vec::new();
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let Some(payload) = addressed_to_bot(line, nick) else {
            continue;
        };
        payloads.push(payload);
        let line = line.strip_suffix(b"\r\n").unwrap_or(line);
        if let Ok(message) = Message::parse(line)
            && let Some(msgid) = message.tag("msgid").flatten()
            && let Some(source) = &message.source
            && let Some(person) = sender(&message)
        {
            workflows.asked(msgid.as_ref(), source.name, person);
        }
    }
    payloads
}

/// If a line the server sent the bot is a message *to* it — private, or a
/// channel message mentioning its nick — the JSON payload for its plugin.
fn addressed_to_bot(line: &[u8], nick: &str) -> Option<String> {
    let line = line.strip_suffix(b"\r\n").unwrap_or(line);
    let message = Message::parse(line).ok()?;
    let Command::Named(verb) = message.command else {
        return None;
    };
    if !verb.eq_ignore_ascii_case("PRIVMSG") {
        return None;
    }
    let source = message.source.as_ref()?;
    if source.name.eq_ignore_ascii_case(nick) {
        return None; // our own echo
    }
    let target = message.params.first()?;
    let text = message.params.get(1)?;
    let private = target.eq_ignore_ascii_case(nick);
    if !private && !mentions(text, nick) {
        return None;
    }
    let msgid = message.tag("msgid").flatten().map(|v| v.to_string());
    Some(
        json!({
            "source": source.name,
            "account": message.tag("account").flatten().map(|v| v.to_string()),
            "target": target,
            "channel": (!private).then_some(*target),
            "private": private,
            "text": text,
            "msgid": msgid,
        })
        .to_string(),
    )
}

/// Whether `text` mentions `nick` as a whole word (`helper:`, `hey helper,`).
fn mentions(text: &str, nick: &str) -> bool {
    text.split(|c: char| !(c.is_alphanumeric() || "-_[]\\\\`^{}|".contains(c)))
        .any(|word| word.eq_ignore_ascii_case(nick))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn mentions_are_whole_words() {
        assert!(mentions("helper: what is rust?", "helper"));
        assert!(mentions("hey Helper, ping", "helper"));
        assert!(!mentions("helpers unite", "helper"));
        assert!(!mentions("nothing here", "helper"));
    }

    #[test]
    fn long_text_is_split_and_capped() {
        let lines = split_lines(&format!("short\n\n{}", "x".repeat(900)));
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0], "short");
        assert_eq!(lines[1].len(), MAX_LINE_BYTES);
        let many = split_lines(&"a\n".repeat(20));
        assert_eq!(many.len(), MAX_SAY_LINES);
        assert!(many.last().unwrap().ends_with("[…]"));
    }

    #[test]
    fn only_addressed_messages_reach_the_plugin() {
        let dm = addressed_to_bot(
            b"@msgid=42T-1 :alice!a@h PRIVMSG helper :hi there\r\n",
            "helper",
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&dm).unwrap();
        assert_eq!(v["private"], true);
        assert_eq!(v["msgid"], "42T-1");
        assert_eq!(v["channel"], serde_json::Value::Null);
        let mention = addressed_to_bot(
            b":bob!b@h PRIVMSG #help :helper: explain lifetimes",
            "helper",
        )
        .unwrap();
        assert!(mention.contains("\"channel\":\"#help\""));
        assert!(addressed_to_bot(b":bob!b@h PRIVMSG #help :unrelated", "helper").is_none());
        assert!(addressed_to_bot(b":helper!b@h PRIVMSG #help :helper echo", "helper").is_none());
        assert!(addressed_to_bot(b":irc.test NOTICE helper :hi", "helper").is_none());
    }

    /// Eve may have the nick by the time the call is refused.
    #[tokio::test]
    async fn a_late_refusal_is_for_who_called_not_for_who_has_the_nick() {
        let server = Server::new(crate::state::ServerInfo {
            name: "t".into(),
            sid: "1AA".into(),
            network: "n".into(),
            description: "test server".into(),
            icon: None,
            version: "v".into(),
            created: "c".into(),
            casemapping: crate::casemap::CaseMapping::Ascii,
            chantypes: "#".into(),
            motd: vec![],
            history_len: 10,
            history_max_targets: 10,
            max_channels: 10,
            cloak_key: None,
            sts: None,
        });
        let join = |id, nick: &str| {
            let (entry, mailbox) = ClientEntry::new(id, "127.0.0.1".to_owned(), 64);
            {
                let mut d = entry.data.lock();
                d.nick = nick.to_owned();
                d.registered = true;
            }
            assert!(server.claim_nick(nick, &entry));
            let peer = SocketAddr::from(([127, 0, 0, 1], 0));
            let mut session = Session::new(server.clone(), entry, peer, None);
            session.registered = true;
            (session, mailbox)
        };
        let refused = |mailbox: &mut crate::state::MailboxRx| {
            let mut notices = 0;
            while let Ok(Outbound::Line(line)) = mailbox.try_recv() {
                notices += usize::from(String::from_utf8_lossy(&line).contains(" NOTICE "));
            }
            notices
        };
        let (mut bot, _bot_mailbox) = join(1, "helper");
        let (mut alice, mut alices) = join(2, "alice");
        let caller = server.local_uid(2);
        run(&mut alice, "NICK alicia");
        let (_eve, mut eves) = join(3, "alice");
        refuse_late(&mut bot, &caller, "");
        assert_eq!((refused(&mut alices), refused(&mut eves)), (1, 0));
        server.teardown_user(&alice.entry, "gone");
        refuse_late(&mut bot, &caller, "");
        assert_eq!((refused(&mut alices), refused(&mut eves)), (0, 0));
    }

    /// Nobody is asked for a nick here.
    struct Channels;

    impl People for Channels {
        fn id_of(&self, _: &str) -> Result<Option<String>, &'static str> {
            Ok(None)
        }

        fn nick_of(&self, _: &str) -> Option<String> {
            None
        }
    }

    /// Eve may have the nick by the time the bot reads the message.
    #[test]
    fn a_workflow_is_of_who_sent_the_message_not_of_who_has_the_nick() {
        let mut all = Workflows::default();
        let asked =
            b"@ferrix.chat/sender=1AB7;msgid=m1;account=alice :alice!a@h PRIVMSG helper :go\r\n\
            @msgid=m2 :services!s@h PRIVMSG helper :go\r\n";
        assert_eq!(addressed_payloads(asked, "helper", &mut all).len(), 2);
        for (id, trigger) in [("w1", "m1"), ("w2", "m2")] {
            let start = json!({"workflow":id,"state":"start","target":"#c","trigger":trigger,"features":["interactive"]});
            let start = Report::parse(&start.to_string()).unwrap();
            all.report(&start, &Channels, || id.to_owned()).unwrap();
        }
        let person = |uid: &str, account: Option<&str>| Person {
            uid: uid.to_owned(),
            account: account.map(str::to_owned),
        };
        let mut may = |id: &str, who: &Person| {
            use base64::Engine;
            let json = json!({"msg":"action","action":"cancel","target":id}).to_string();
            let value = base64::engine::general_purpose::STANDARD.encode(json);
            let signal = Signal::decode(&value).unwrap();
            all.signal(&signal, "alice", who, false).is_some()
        };
        assert!(!may("w1", &person("1AB9", Some("eve"))));
        assert!(may("w1", &person("1AB7", None)));
        assert!(may("w1", &person("1AB8", Some("alice"))));
        assert!(!may("w2", &person("1AB7", Some("alice"))));
    }

    /// Whatever the order in which they arrive, the commands are those of the
    /// last instance of the plugin.
    #[test]
    fn commands_of_an_earlier_instance_do_not_come_back() {
        let list = |name: &str| {
            let json = json!({"commands":[{"name":name,"description":"d","contexts":["pm"]}]});
            List::parse(&json.to_string()).unwrap()
        };
        let bots = Bots::default();
        let has = |name: &str| bots.list("p").is_some_and(|l| l.has(name));
        bots.describe("p", 1, list("old"));
        assert!(has("old"));
        bots.describe("p", 2, list("new"));
        bots.describe("p", 1, list("late"));
        bots.retire("p", 2);
        assert!(has("new"));
        // The next one describes none, and then it is unloaded.
        bots.retire("p", 3);
        bots.describe("p", 2, list("late"));
        assert!(bots.list("p").is_none());
    }

    #[test]
    fn each_line_of_a_queue_entry_reaches_the_plugin() {
        let entry = b":alice!a@h PRIVMSG helper :one\r\n\
            :alice!a@h PRIVMSG #help :unrelated\r\n\
            :alice!a@h PRIVMSG helper :two\r\n";
        let texts: Vec<String> = addressed_payloads(entry, "helper", &mut Workflows::default())
            .iter()
            .map(|p| {
                let v: serde_json::Value = serde_json::from_str(p).unwrap();
                v["text"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(texts, ["one", "two"]);
    }
}
