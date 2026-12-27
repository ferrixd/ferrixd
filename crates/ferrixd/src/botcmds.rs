//! `draft/bot-cmds`: commands that bots describe and clients call.
//!
//! The protocol is between clients and bots; the server relays its tags like
//! any others. It has two things to do itself:
//!
//! - A list too long for one tag comes in a `BATCH` of the type
//!   `draft/bot-cmds` ([`Part`] is one message of it, also between servers).
//! - The bots of plugins (see [`crate::bot`]) describe their commands with
//!   the host function `bot_commands`. [`List`] holds that description and
//!   checks calls, so that a plugin only sees calls that fit it.

use std::collections::HashSet;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::bottools;
use crate::cap::Cap;

/// Asks for the commands of a bot, or of all bots in a channel.
pub const QUERY_TAG: &str = "+draft/bot-cmds-query";
/// Carries a list of commands (base64 of JSON), or a piece of one.
pub const LIST_TAG: &str = "+draft/bot-cmds";
/// Says that a bot's list is another one now.
pub const CHANGED_TAG: &str = "+draft/bot-cmds-changed";
/// Calls a command (base64 of JSON).
pub const CALL_TAG: &str = "+draft/bot-cmd";
/// Says on a `NOTICE` why a call was refused.
pub const ERROR_TAG: &str = "+draft/bot-cmd-error";

/// The type of the batch a long list comes in.
pub const BATCH_TYPE: &str = "draft/bot-cmds";
/// Most messages in such a batch.
pub const MAX_PARTS: usize = 64;
/// Most bytes of the values in such a batch, all messages together.
pub const MAX_BATCH_BYTES: usize = 32 * 1024;
/// Bytes of the value the server's own bots put into one message.
const PART_BYTES: usize = 3000;

/// Largest description a plugin may give (JSON). As base64 it fits a batch.
pub const MAX_LIST_BYTES: usize = 24 * 1024;
const MAX_COMMANDS: usize = 64;
const MAX_OPTIONS: usize = 16;
const MAX_CHOICES: usize = 64;
const MAX_NAME: usize = 32;
/// Characters of a description, and of a choice.
const MAX_WORDS: usize = 200;
/// Bytes of a text in a call.
const MAX_VALUE_BYTES: usize = 1000;

/// The tag that marks a piece of a batch between servers.
const PART_TAG: &str = "ferrix.chat/batch";

/// Whether client tags ask for or answer with a list, or call a command. They
/// are of use for the moment only and never stored, whatever else they come
/// with.
#[must_use]
pub fn is_momentary(tags: &str) -> bool {
    tags.split(';').any(|tag| {
        matches!(
            tag.split('=').next(),
            Some(QUERY_TAG | LIST_TAG | CHANGED_TAG | CALL_TAG)
        )
    })
}

/// The batches of bots: each holds `TAGMSG`s, which only make sense together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchKind {
    /// A list of commands ([`BATCH_TYPE`]).
    Commands,
    /// All of a finished workflow ([`bottools::WORKFLOW_BATCH`]), by its ID.
    Workflow(String),
    /// A long text ([`bottools::STREAM_BATCH`]) of a workflow and a step.
    Stream(String, String),
}

impl BatchKind {
    /// The kind of a batch by its type and the parameters after it. `None` if
    /// it is not of this family, `Some(Err)` if its IDs are no good.
    #[must_use]
    pub fn parse(name: &str, params: &[&str]) -> Option<Result<Self, ()>> {
        let id = |id: &str| bottools::is_id(id).then(|| id.to_owned()).ok_or(());
        Some(match name {
            BATCH_TYPE => Ok(Self::Commands),
            bottools::WORKFLOW_BATCH => match params {
                [wid] => id(wid).map(Self::Workflow),
                _ => Err(()),
            },
            bottools::STREAM_BATCH => match params {
                [wid, sid] => id(wid).and_then(|wid| id(sid).map(|sid| Self::Stream(wid, sid))),
                _ => Err(()),
            },
            _ => return None,
        })
    }

    /// The capability a client needs for it.
    #[must_use]
    pub fn cap(&self) -> Cap {
        match self {
            Self::Commands => Cap::BotCmds,
            Self::Workflow(_) | Self::Stream(..) => Cap::BotTools,
        }
    }

    /// The tag each message of it carries.
    #[must_use]
    pub fn tag(&self) -> &'static str {
        match self {
            Self::Commands => LIST_TAG,
            Self::Workflow(_) | Self::Stream(..) => bottools::TAG,
        }
    }

    /// The code of the `FAIL` for a wrong one.
    #[must_use]
    pub fn error(&self) -> &'static str {
        match self {
            Self::Commands => "BOT_CMDS_INVALID",
            Self::Workflow(_) | Self::Stream(..) => "BOT_TOOLS_INVALID",
        }
    }

    /// The type and the IDs, with `separator` between them.
    #[must_use]
    pub fn words(&self, separator: char) -> String {
        match self {
            Self::Commands => BATCH_TYPE.to_owned(),
            Self::Workflow(wid) => format!("{}{separator}{wid}", bottools::WORKFLOW_BATCH),
            Self::Stream(wid, sid) => {
                format!("{}{separator}{wid}{separator}{sid}", bottools::STREAM_BATCH)
            }
        }
    }
}

/// The place of a message in a batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    /// Which batch.
    pub kind: BatchKind,
    /// The reference of the batch towards clients.
    pub reference: String,
    /// The place, from 0.
    pub index: usize,
    /// How many there are.
    pub count: usize,
}

impl Part {
    /// `tags` for a linked server, marked with this place.
    #[must_use]
    pub fn mark(&self, tags: &str) -> String {
        let Part {
            kind,
            reference,
            index,
            count,
        } = self;
        let words = kind.words(',');
        // The IDs come last: the type alone does not say how many there are.
        let (name, ids) = words.split_once(',').unwrap_or((&words, ""));
        let ids = if ids.is_empty() {
            String::new()
        } else {
            format!(",{ids}")
        };
        format!("{PART_TAG}={name},{reference},{index},{count}{ids};{tags}")
    }

    /// Take the mark off tags from a linked server. A server that does not
    /// know it passes the messages on one by one, and clients ignore them.
    #[must_use]
    pub fn unmark(tags: &str) -> (Option<Part>, &str) {
        let Some((mark, rest)) = tags
            .strip_prefix(PART_TAG)
            .and_then(|t| t.strip_prefix('='))
            .and_then(|t| t.split_once(';'))
        else {
            return (None, tags);
        };
        let fields: Vec<&str> = mark.split(',').collect();
        let part = (|| {
            let [name, reference, index, count, ids @ ..] = fields.as_slice() else {
                return None;
            };
            let kind = BatchKind::parse(name, ids)?.ok()?;
            let index = index.parse().ok()?;
            let count = count.parse().ok()?;
            (crate::session::valid_batch_reference(reference)
                && index < count
                && count <= MAX_PARTS)
                .then(|| Part {
                    kind,
                    reference: (*reference).to_owned(),
                    index,
                    count,
                })
        })();
        (part, rest)
    }
}

/// Where a command may be called.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Context {
    /// In a channel, for all to see.
    Public,
    /// About a channel, between the caller and the bot.
    Private,
    /// In a private message.
    Pm,
}

impl Context {
    /// The name on the wire.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Context::Public => "public",
            Context::Private => "private",
            Context::Pm => "pm",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    String,
    Int,
    Bool,
    User,
    Channel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionSpec {
    name: String,
    #[serde(rename = "type")]
    kind: Kind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    required: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    choices: Vec<Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "kebab-case")]
struct Requires {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_channel_rank: Option<Rank>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    account: bool,
}

/// What somebody is in a channel. ferrixd knows two of the five ranks of the
/// specification; a plugin that names another one is told so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rank {
    /// `+v`
    Voice,
    /// `+o`
    Op,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    name: String,
    description: String,
    contexts: Vec<Context>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    options: Vec<OptionSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requires: Option<Requires>,
}

/// The commands of one bot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct List {
    commands: Vec<Spec>,
}

fn is_name(name: &str) -> bool {
    (1..=MAX_NAME).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn is_plain(text: &str) -> bool {
    text.chars().count() <= MAX_WORDS && !text.chars().any(char::is_control)
}

impl List {
    /// Read and check a plugin's description.
    ///
    /// # Errors
    ///
    /// Says what is wrong with it.
    pub fn parse(json: &str) -> Result<List, String> {
        if json.len() > MAX_LIST_BYTES {
            return Err(format!("longer than {MAX_LIST_BYTES} bytes"));
        }
        let list: List = serde_json::from_str(json).map_err(|e| e.to_string())?;
        if list.commands.len() > MAX_COMMANDS {
            return Err(format!("more than {MAX_COMMANDS} commands"));
        }
        let mut names = HashSet::new();
        for command in &list.commands {
            let name = &command.name;
            if !is_name(name) || !names.insert(name) {
                return Err(format!(
                    "{name:?} is no command name (a-z, 0-9, - and _, at most {MAX_NAME}), or there twice"
                ));
            }
            command.check().map_err(|e| format!("{name}: {e}"))?;
        }
        Ok(list)
    }

    /// The commands as JSON.
    #[must_use]
    pub fn commands(&self) -> serde_json::Value {
        serde_json::to_value(&self.commands).unwrap_or_default()
    }

    /// Their names.
    #[must_use]
    pub fn names(&self) -> Vec<&str> {
        self.commands.iter().map(|c| c.name.as_str()).collect()
    }

    /// Whether one of them can be called by anybody, outside of channels.
    #[must_use]
    pub fn in_pm(&self) -> bool {
        self.commands
            .iter()
            .any(|c| c.contexts.contains(&Context::Pm))
    }

    /// The value of [`LIST_TAG`], in pieces of one message each.
    #[must_use]
    pub fn pieces(&self) -> Vec<String> {
        let json = serde_json::to_string(self).unwrap_or_default();
        let value = STANDARD.encode(json);
        value
            .as_bytes()
            .chunks(PART_BYTES)
            .map(|piece| String::from_utf8_lossy(piece).into_owned())
            .collect()
    }

    /// Check a call against the description. `Ok` holds the options the
    /// command knows, each of the right type.
    ///
    /// # Errors
    ///
    /// Says why the call is refused.
    pub fn check(
        &self,
        call: &Call,
        context: Context,
        rank: Option<Rank>,
        account: bool,
    ) -> Result<Map<String, Value>, Refusal> {
        let Some(command) = self
            .commands
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(&call.name))
        else {
            return Err(Refusal::new("INVALID_COMMAND", "There is no such command"));
        };
        if !command.contexts.contains(&context) {
            let text = match context {
                Context::Public => "This command does not work in public",
                Context::Private => "This command does not work privately in a channel",
                Context::Pm => "This command needs a channel",
            };
            return Err(Refusal::new("BAD_CONTEXT", text));
        }
        if let Some(requires) = &command.requires {
            if requires.account && !account {
                return Err(Refusal::new("NOT_PERMITTED", "Log in to use this command"));
            }
            if requires.min_channel_rank > rank {
                return Err(Refusal::new(
                    "NOT_PERMITTED",
                    "You may not use this command in this channel",
                ));
            }
        }
        let mut options = Map::new();
        for option in &command.options {
            let name = &option.name;
            match call.options.get(name) {
                Some(value) if option.takes(value) => {
                    options.insert(name.clone(), value.clone());
                }
                Some(_) => {
                    return Err(Refusal::new(
                        "INVALID_OPTIONS",
                        format!("The value of {name} does not fit"),
                    ));
                }
                None if option.required => {
                    return Err(Refusal::new(
                        "INVALID_OPTIONS",
                        format!("{name} is missing"),
                    ));
                }
                None => {}
            }
        }
        if let Some(name) = call.options.keys().find(|k| !options.contains_key(*k)) {
            let name: String = name.chars().filter(|c| !c.is_control()).take(32).collect();
            return Err(Refusal::new(
                "INVALID_OPTIONS",
                format!("There is no option {name}"),
            ));
        }
        Ok(options)
    }

    /// Whether there is a command of this name.
    #[must_use]
    pub fn has(&self, name: &str) -> bool {
        self.commands
            .iter()
            .any(|c| c.name.eq_ignore_ascii_case(name))
    }
}

impl Spec {
    fn check(&self) -> Result<(), String> {
        if self.description.is_empty() || !is_plain(&self.description) {
            return Err(format!(
                "needs a description of 1 to {MAX_WORDS} characters"
            ));
        }
        if self.contexts.is_empty() {
            return Err("needs a context".to_owned());
        }
        // A direct message has no channel to have a rank in: anybody could
        // call it there.
        let ranked = self
            .requires
            .as_ref()
            .is_some_and(|r| r.min_channel_rank.is_some());
        if ranked && self.contexts.contains(&Context::Pm) {
            return Err("a command with min-channel-rank cannot have the context pm".to_owned());
        }
        if self.options.len() > MAX_OPTIONS {
            return Err(format!("has more than {MAX_OPTIONS} options"));
        }
        let mut names = HashSet::new();
        for option in &self.options {
            let name = &option.name;
            if !is_name(name) || !names.insert(name) {
                return Err(format!("{name:?} is no option name, or there twice"));
            }
            if !is_plain(&option.description) || option.choices.len() > MAX_CHOICES {
                return Err(format!(
                    "{name}: the description or the choices are too long"
                ));
            }
            for choice in &option.choices {
                if !option.kind.fits(choice) || !choice.as_str().is_none_or(is_plain) {
                    return Err(format!("{name}: a choice does not fit the type"));
                }
            }
        }
        Ok(())
    }
}

impl OptionSpec {
    fn takes(&self, value: &Value) -> bool {
        self.kind.fits(value) && (self.choices.is_empty() || self.choices.contains(value))
    }
}

impl Kind {
    fn fits(self, value: &Value) -> bool {
        match self {
            Kind::String => value.as_str().is_some_and(|s| s.len() <= MAX_VALUE_BYTES),
            Kind::Int => value.is_i64(),
            Kind::Bool => value.is_boolean(),
            // One word that can stand in an IRC line.
            Kind::User | Kind::Channel => value.as_str().is_some_and(|s| {
                (1..=64).contains(&s.len())
                    && !s.starts_with(':')
                    && s.starts_with(['#', '&']) == matches!(self, Kind::Channel)
                    && !s.chars().any(|c| c.is_control() || matches!(c, ' ' | ','))
            }),
        }
    }
}

/// A call, as a client sent it.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Call {
    /// The command.
    pub name: String,
    /// The values given.
    #[serde(default)]
    pub options: Map<String, Value>,
    /// The bot meant, in a channel with several.
    #[serde(default)]
    pub bot: Option<String>,
    /// The channel a call to the bot itself is about.
    #[serde(default)]
    pub channel: Option<String>,
}

impl Call {
    /// Read the value of [`CALL_TAG`].
    #[must_use]
    pub fn decode(value: &str) -> Option<Call> {
        serde_json::from_slice(&STANDARD.decode(value).ok()?).ok()
    }
}

/// Why a call is refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The value of [`ERROR_TAG`].
    pub code: &'static str,
    /// The same for people.
    pub text: String,
}

impl Refusal {
    fn new(code: &'static str, text: impl Into<String>) -> Self {
        Self {
            code,
            text: text.into(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const WEATHER: &str = r#"{"commands":[
        {"name":"weather","description":"Look it up.","contexts":["public","pm"],
         "options":[{"name":"city","type":"string","required":true,"choices":["london","paris"]},
                    {"name":"days","type":"int"}]},
        {"name":"purge","description":"Clean up.","contexts":["private"],
         "requires":{"min-channel-rank":"op","account":true}}]}"#;

    fn call(json: &str) -> Call {
        Call::decode(&STANDARD.encode(json)).unwrap()
    }

    #[test]
    fn a_description_is_checked() {
        assert!(List::parse(WEATHER).is_ok());
        let one = |fields: &str| {
            List::parse(&format!(
                r#"{{"commands":[{{"name":"a","description":"d","contexts":["pm"]{fields}}}]}}"#
            ))
        };
        assert!(one("").is_ok());
        for bad in [
            r#","colour":"red""#,
            r#","options":[{"name":"x y","type":"int"}]"#,
            r#","options":[{"name":"x","type":"float"}]"#,
            r#","options":[{"name":"x","type":"int","choices":["one"]}]"#,
            r#","options":[{"name":"x","type":"int"},{"name":"x","type":"int"}]"#,
            r#","requires":{"min-channel-rank":"owner"}"#,
            r#","requires":{"min-channel-rank":"op"}"#,
        ] {
            assert!(one(bad).is_err(), "{bad}");
        }
        for bad in [
            r#"{"commands":[{"name":"A b","description":"d","contexts":["pm"]}]}"#,
            r#"{"commands":[{"name":"a","description":"","contexts":["pm"]}]}"#,
            r#"{"commands":[{"name":"a","description":"d\nd","contexts":["pm"]}]}"#,
            r#"{"commands":[{"name":"a","description":"d","contexts":[]}]}"#,
            r#"{"commands":7}"#,
        ] {
            assert!(List::parse(bad).is_err(), "{bad}");
        }
        assert!(List::parse(&" ".repeat(MAX_LIST_BYTES + 1)).is_err());
    }

    #[test]
    fn a_call_is_checked_against_the_description() {
        let list = List::parse(WEATHER).unwrap();
        let check = |json: &str, context, rank, account| {
            list.check(&call(json), context, rank, account)
                .map(|options| Value::Object(options).to_string())
                .map_err(|refusal| refusal.code)
        };
        let public = |json: &str| check(json, Context::Public, None, false);
        assert_eq!(
            public(r#"{"name":"Weather","options":{"days":2,"city":"paris"}}"#),
            Ok(r#"{"city":"paris","days":2}"#.to_owned())
        );
        for (json, code) in [
            (r#"{"name":"nope"}"#, "INVALID_COMMAND"),
            (r#"{"name":"weather"}"#, "INVALID_OPTIONS"),
            (
                r#"{"name":"weather","options":{"city":"rome"}}"#,
                "INVALID_OPTIONS",
            ),
            (
                r#"{"name":"weather","options":{"city":"paris","days":"2"}}"#,
                "INVALID_OPTIONS",
            ),
            (
                r#"{"name":"weather","options":{"city":"paris","x":1}}"#,
                "INVALID_OPTIONS",
            ),
            (r#"{"name":"purge"}"#, "BAD_CONTEXT"),
        ] {
            assert_eq!(public(json), Err(code), "{json}");
        }
        let purge = |rank, account| check(r#"{"name":"purge"}"#, Context::Private, rank, account);
        assert_eq!(purge(Some(Rank::Op), true), Ok("{}".to_owned()));
        assert_eq!(purge(Some(Rank::Op), false), Err("NOT_PERMITTED"));
        assert_eq!(purge(Some(Rank::Voice), true), Err("NOT_PERMITTED"));
        assert_eq!(purge(None, true), Err("NOT_PERMITTED"));
    }

    #[test]
    fn values_that_name_somebody_are_one_word() {
        assert!(Kind::User.fits(&"alice".into()));
        assert!(Kind::Channel.fits(&"#rust".into()));
        for bad in ["", "a b", "a,b", ":a", "#rust", "a\r\nQUIT"] {
            assert!(!Kind::User.fits(&bad.into()), "{bad:?}");
        }
        assert!(!Kind::Channel.fits(&"alice".into()));
        assert!(!Kind::Int.fits(&serde_json::json!(1.5)));
    }

    #[test]
    fn a_long_list_comes_in_pieces_that_fit_a_batch() {
        let words = "ä".repeat(MAX_WORDS);
        let commands: Vec<String> = (0..50)
            .map(|i| format!(r#"{{"name":"c{i}","description":"{words}","contexts":["pm"]}}"#))
            .collect();
        let json = format!(r#"{{"commands":[{}]}}"#, commands.join(","));
        let list = List::parse(&json).unwrap();
        let pieces = list.pieces();
        assert!(pieces.len() > 1 && pieces.len() <= MAX_PARTS);
        assert!(pieces.iter().all(|p| p.len() <= PART_BYTES));
        let value = pieces.concat();
        assert!(value.len() <= MAX_BATCH_BYTES);
        let read: List = serde_json::from_slice(&STANDARD.decode(value).unwrap()).unwrap();
        assert_eq!(read, list);
    }

    #[test]
    fn the_place_in_a_batch_survives_a_link() {
        let part = Part {
            kind: BatchKind::Commands,
            reference: "42F-1".to_owned(),
            index: 1,
            count: 3,
        };
        let marked = part.mark("+draft/bot-cmds=eyJ9");
        assert_eq!(Part::unmark(&marked), (Some(part), "+draft/bot-cmds=eyJ9"));
        assert_eq!(Part::unmark("+typing=active"), (None, "+typing=active"));
        for bad in ["x,a,0,1", "draft/bot-cmds,a b,0,1", "draft/bot-cmds,a,2,2"] {
            let marked = format!("{PART_TAG}={bad};+x");
            assert_eq!(Part::unmark(&marked), (None, "+x"));
        }
    }
}
