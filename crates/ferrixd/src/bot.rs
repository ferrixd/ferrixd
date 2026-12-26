//! Plugin-owned bot pseudo-clients (`[plugins.bots.<plugin>]`, `bot` grant).
//!
//! A bot is a real [`Session`] without a socket: its commands go through the
//! ordinary dispatcher (so JOIN, PRIVMSG, `+reply` threads, bot-mode
//! `+B`, flood and plugin policy all apply exactly as for a user), and the
//! lines the server would have written to its socket arrive in its mailbox
//! instead. From that mailbox the bot reports mentions and private messages
//! to its plugin (`ferrix_on_bot_message`), which answers with `bot_say`.
//! `ferrix_on_bot_status` tells the plugin when its bot comes and goes.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use ferrix_protocol::{Command, Message};
use serde_json::json;
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::config::BotConfig;
use crate::session::Session;
use crate::state::{ClientEntry, Outbound, Server};

/// Most lines one `bot_say` may produce (after splitting).
const MAX_SAY_LINES: usize = 8;
/// Longest single line a bot sends (bytes, split on char boundaries).
const MAX_LINE_BYTES: usize = 400;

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
    },
}

/// The running bots, by owning plugin.
#[derive(Debug, Default)]
pub struct Bots {
    handles: DashMap<String, mpsc::Sender<BotCommand>>,
}

impl Bots {
    /// Queue a command for `plugin`'s bot. `false` if it has none (or its
    /// queue is full).
    pub fn send(&self, plugin: &str, command: BotCommand) -> bool {
        self.handles
            .get(plugin)
            .is_some_and(|tx| tx.try_send(command).is_ok())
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
    server.bots.handles.insert(plugin.to_owned(), tx);
    let server = server.clone();
    let plugin = plugin.to_owned();
    let mut config = config.clone();
    tokio::spawn(async move {
        let mut pause = FIRST_RETURN;
        loop {
            let started = Instant::now();
            let end = bot_task(&server, &plugin, &config, commands).await;
            // From here on, commands are refused.
            server.bots.handles.remove(&plugin);
            for channel in end.channels {
                if !config.channels.contains(&channel) {
                    config.channels.push(channel);
                }
            }
            if end.registered {
                tell(&server, &plugin, &end.nick, Some(&end.reason));
            }
            if !config.reconnect || server.is_draining() {
                return;
            }
            if started.elapsed() >= SETTLED {
                pause = FIRST_RETURN;
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(LAST_RETURN);
            if server.is_draining() {
                return;
            }
            let (tx, rx) = mpsc::channel(64);
            server.bots.handles.insert(plugin.clone(), tx);
            commands = rx;
        }
    });
}

/// Tell the plugin that its bot came (`gone` is `None`) or went.
fn tell(server: &Arc<Server>, plugin: &str, nick: &str, gone: Option<&str>) {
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
    /// The channels it was in.
    channels: Vec<String>,
}

async fn bot_task(
    server: &Arc<Server>,
    plugin: &str,
    config: &BotConfig,
    mut commands: mpsc::Receiver<BotCommand>,
) -> End {
    let id = server.alloc_id();
    let (entry, mut mailbox) = ClientEntry::new(id, "127.0.0.1".to_owned(), 4096);
    {
        let mut d = entry.data.lock();
        d.secure = true;
        d.host = format!("bot.{}", server.info.name);
    }
    let peer: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut session = Session::new(server.clone(), entry.clone(), peer, None);
    session.internal = true;
    run(&mut session, "CAP REQ :message-tags server-time");
    let mut nick = config.nick.clone();
    for _ in 0..4 {
        run(&mut session, &format!("NICK {nick}"));
        if server.fold(&entry.nick()) == server.fold(&nick) {
            break;
        }
        nick.push('_');
    }
    run(&mut session, &format!("USER bot 0 * :{}", config.realname));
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
            channels: Vec::new(),
        };
    }
    let nick = entry.nick();
    run(&mut session, &format!("MODE {nick} +B"));
    for channel in &config.channels {
        run(&mut session, &format!("JOIN {channel}"));
    }
    info!(event = "plugin.bot_up", %plugin, %nick, "plugin bot connected");
    tell(server, plugin, &nick, None);

    let reason = loop {
        tokio::select! {
            () = entry.kill.notified() => {
                break entry.take_kill_reason().unwrap_or_else(|| "Killed".to_owned());
            }
            command = commands.recv() => {
                let Some(command) = command else { break "Plugin unloaded".to_owned() };
                execute(&mut session, command);
            }
            line = mailbox.recv() => {
                let Some(line) = line else { break "Mailbox closed".to_owned() };
                let bytes = match line {
                    Outbound::Line(bytes) | Outbound::Close(bytes) => bytes,
                };
                for payload in addressed_payloads(&bytes, &entry.nick()) {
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
    };
    info!(event = "plugin.bot_down", %plugin, %reason, "plugin bot disconnected");
    let (nick, channels) = (entry.nick(), entry.data.lock().channels.clone());
    let channels = channels
        .iter()
        .filter_map(|folded| Some(server.find_channel(folded)?.data.lock().name.clone()))
        .collect();
    server.teardown_user(&entry, &reason);
    End {
        registered: true,
        nick,
        reason,
        channels,
    }
}

fn execute(session: &mut Session, command: BotCommand) {
    match command {
        BotCommand::Join(channel) => run(session, &format!("JOIN {channel}")),
        BotCommand::Part(channel, reason) => run(session, &format!("PART {channel} :{reason}")),
        BotCommand::Say {
            target,
            text,
            reply_to,
            notice,
        } => {
            let verb = if notice { "NOTICE" } else { "PRIVMSG" };
            let tag = reply_to
                .map(|id| format!("@+reply={id};+draft/reply={id} "))
                .unwrap_or_default();
            for line in split_lines(&text) {
                run(session, &format!("{tag}{verb} {target} :{line}"));
            }
        }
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
fn addressed_payloads(bytes: &[u8], nick: &str) -> Vec<String> {
    bytes
        .split_inclusive(|b| *b == b'\n')
        .filter_map(|line| addressed_to_bot(line, nick))
        .collect()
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

    #[test]
    fn each_line_of_a_queue_entry_reaches_the_plugin() {
        let entry = b":alice!a@h PRIVMSG helper :one\r\n\
            :alice!a@h PRIVMSG #help :unrelated\r\n\
            :alice!a@h PRIVMSG helper :two\r\n";
        let texts: Vec<String> = addressed_payloads(entry, "helper")
            .iter()
            .map(|p| {
                let v: serde_json::Value = serde_json::from_str(p).unwrap();
                v["text"].as_str().unwrap().to_owned()
            })
            .collect();
        assert_eq!(texts, ["one", "two"]);
    }
}
