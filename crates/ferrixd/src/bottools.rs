//! `draft/bot-tools`: bots show the steps of their work, and users steer it.
//!
//! Everything is in one tag, [`TAG`]: base64 of a JSON object. The server
//! relays it to clients with the capability only ([`strip`], [`is_all`]).
//!
//! The bots of plugins (see [`crate::bot`]) report with the host function
//! `bot_workflow`. [`Workflows`] holds what such a bot is doing: it limits the
//! reports, ends the ones that were forgotten, and decides whose signals reach
//! the plugin.

use std::collections::{HashMap, VecDeque};
use std::sync::Weak;
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::state::ChannelEntry;

/// The tag with a workflow, a step or a signal.
pub const TAG: &str = "+draft/bot-tools";
/// The batch with all messages of a finished workflow.
pub const WORKFLOW_BATCH: &str = "draft/bot-tools-workflow";
/// The batch with the pieces of one long text.
pub const STREAM_BATCH: &str = "draft/bot-tools-content-stream";

/// Most bytes of JSON behind one tag.
const MAX_JSON: usize = 3000;
/// Bytes of JSON a piece of a long text may take.
const PIECE_BYTES: usize = 2600;
/// Most pieces of a long text. What is longer is cut.
const MAX_PIECES: usize = 8;
/// Largest report a plugin may give.
pub const MAX_REPORT_BYTES: usize = 32 * 1024;
/// Workflows of a bot at the same time.
const MAX_LIVE: usize = 32;
/// Steps of a workflow, and reports about it.
const MAX_STEPS: usize = 64;
const MAX_REPORTS: usize = 256;
/// A workflow nobody heard of for this long has failed.
const IDLE: Duration = Duration::from_secs(600);
/// Messages remembered to know who asked for something.
const MAX_ASKED: usize = 256;
/// Longest text of an `input` signal, in bytes.
const MAX_INPUT: usize = 1000;
const MAX_ID: usize = 64;

/// Whether one of the client tags is ours.
#[must_use]
pub fn is_in(tags: &str) -> bool {
    tags.contains(TAG) && tags.split(';').any(is_ours)
}

fn is_ours(tag: &str) -> bool {
    tag.split('=').next() == Some(TAG)
}

/// The client tags for a connection without the capability.
#[must_use]
pub fn strip(tags: &str) -> String {
    let kept: Vec<&str> = tags.split(';').filter(|tag| !is_ours(tag)).collect();
    kept.join(";")
}

/// Whether these client tags say nothing without the capability. Asking for
/// them to be kept is no content of its own.
#[must_use]
pub fn is_all(tags: &str) -> bool {
    is_in(tags)
        && tags
            .split(';')
            .all(|tag| is_ours(tag) || tag.split('=').next() == Some("+draft/persist"))
}

/// Whether `id` can name a workflow or a step: it stands in a `BATCH` line and
/// in a tag between servers.
#[must_use]
pub fn is_id(id: &str) -> bool {
    (1..=MAX_ID).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b'+'))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum State {
    Start,
    Reasoning,
    Running,
    PendingApproval,
    Complete,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Feature {
    Interactive,
    Reasoning,
    Approval,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum StepKind {
    Reasoning,
    ToolCall,
    ToolResult,
    Text,
}

/// What a plugin says about a workflow, or with `step` about a step of it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    workflow: String,
    state: State,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    trigger: Option<String>,
    #[serde(default)]
    features: Vec<Feature>,
    #[serde(default)]
    step: Option<String>,
    #[serde(default, rename = "type")]
    kind: Option<StepKind>,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    /// The instance of the plugin that reports, set by the host.
    #[serde(skip)]
    pub instance: u64,
}

impl Report {
    /// Read and check what a plugin gave.
    ///
    /// # Errors
    ///
    /// Says what is wrong with it.
    pub fn parse(json: &str) -> Result<Report, String> {
        if json.len() > MAX_REPORT_BYTES {
            return Err(format!("longer than {MAX_REPORT_BYTES} bytes"));
        }
        let report: Report = serde_json::from_str(json).map_err(|e| e.to_string())?;
        report.check()?;
        Ok(report)
    }

    /// Where a workflow that starts happens.
    #[must_use]
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    fn check(&self) -> Result<(), &'static str> {
        if !is_id(&self.workflow) || self.step.as_deref().is_some_and(|s| !is_id(s)) {
            return Err("an ID is 1 to 64 of a-z, A-Z, 0-9, -, _, ., ~ and +");
        }
        let texts = [&self.name, &self.tool, &self.label];
        if texts
            .into_iter()
            .flatten()
            .any(|t| t.chars().count() > 200 || t.chars().any(char::is_control))
        {
            return Err("name, tool and label are at most 200 characters on one line");
        }
        if self.trigger.as_deref().is_some_and(|t| t.len() > 200) {
            return Err("trigger is no message ID");
        }
        if self.step.is_none() {
            if self.state == State::PendingApproval {
                return Err("only a step waits for approval");
            }
            if self.kind.is_some()
                || self.tool.is_some()
                || self.label.is_some()
                || self.content.is_some()
            {
                return Err("type, tool, label and content belong to a step");
            }
            if (self.state == State::Start) != self.target.is_some() {
                return Err("the start of a workflow has a target, and nothing else has one");
            }
            return Ok(());
        }
        if self.state == State::Reasoning {
            return Err("reasoning is a state of a workflow");
        }
        if self.target.is_some() || self.name.is_some() || self.trigger.is_some() {
            return Err("target, name and trigger belong to a workflow");
        }
        match (self.kind, &self.content) {
            (None, _) => Err("a step needs a type"),
            (Some(StepKind::ToolCall), _) if self.tool.is_none() => Err("a tool-call needs a tool"),
            (Some(StepKind::ToolCall), Some(Value::Object(_)) | None)
            | (
                Some(StepKind::Reasoning | StepKind::ToolResult | StepKind::Text),
                Some(Value::String(_)) | None,
            ) => Ok(()),
            (Some(StepKind::ToolCall), _) => Err("the content of a tool-call is an object"),
            _ => Err("the content of this step is a string"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Verb {
    Cancel,
    Approve,
    Reject,
    Input,
}

/// A signal of a user to a bot.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Signal {
    action: Verb,
    target: String,
    #[serde(default)]
    content: Option<String>,
}

impl Signal {
    /// Read the value of [`TAG`]. `None` for anything but a signal.
    #[must_use]
    pub fn decode(value: &str) -> Option<Signal> {
        if value.len() > MAX_JSON.div_ceil(3) * 4 {
            return None;
        }
        let json: Value = serde_json::from_slice(&STANDARD.decode(value).ok()?).ok()?;
        if json.get("msg")? != "action" {
            return None;
        }
        let signal: Signal = serde_json::from_value(json).ok()?;
        match (signal.action, &signal.content) {
            (Verb::Input, Some(text)) => (!text.trim().is_empty()
                && text.len() <= MAX_INPUT
                && !text.chars().any(|c| c.is_control() && c != '\n'))
            .then_some(signal),
            (Verb::Input, None) => None,
            _ => Some(Signal {
                content: None,
                ..signal
            }),
        }
    }
}

/// Somebody the server knows: by the connection, and by the account.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Person {
    /// The network-wide ID of the connected user.
    pub uid: String,
    /// The account, if logged in.
    pub account: Option<String>,
}

impl Person {
    fn is(&self, other: &Person) -> bool {
        self.uid == other.uid || (self.account.is_some() && self.account == other.account)
    }
}

/// Who has which nick now.
pub trait People {
    /// The ID of the user `target` names, or `None` for a channel.
    ///
    /// # Errors
    ///
    /// Says that nobody has this nick.
    fn id_of(&self, target: &str) -> Result<Option<String>, &'static str>;
    /// The nick of the user with this ID, if still connected.
    fn nick_of(&self, uid: &str) -> Option<String>;
    /// The channel `target` names, with the prefix of a message to its
    /// operators only.
    fn channel_of(&self, _target: &str) -> Option<Channel> {
        None
    }
    /// The name this channel has now, if it still is there.
    fn name_of(&self, _channel: &Channel) -> Option<String> {
        None
    }
}

/// A channel, whatever its name is, and the prefix before the name.
pub type Channel = (String, Weak<ChannelEntry>);

/// Whom or what a workflow is for.
#[derive(Debug, Clone)]
enum Place {
    /// The user with this ID.
    User(String),
    Channel(Channel),
    /// Somewhere without an identity: only the name counts.
    Named,
}

impl Place {
    fn of(people: &dyn People, target: &str) -> Result<Place, &'static str> {
        Ok(match people.id_of(target)? {
            Some(uid) => Place::User(uid),
            None => people
                .channel_of(target)
                .map_or(Place::Named, Place::Channel),
        })
    }

    /// Its name now, or `None` if it is gone.
    fn name(&self, people: &dyn People, given: &str) -> Option<String> {
        match self {
            Place::User(uid) => people.nick_of(uid),
            Place::Channel(channel) => people.name_of(channel),
            Place::Named => Some(given.to_owned()),
        }
    }
}

/// A workflow that is over, or never began: an answer may still come.
#[derive(Debug)]
struct Ended {
    id: String,
    instance: u64,
    given: String,
    place: Place,
}

/// What the bot's answer is for a workflow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The end of the workflow.
    Ends {
        /// Whom it goes to, by the name that is right now.
        target: String,
        /// The value of [`TAG`] for the answer.
        value: String,
        /// The one for the case that the answer does not get through.
        lost: String,
    },
    /// The workflow was over before. The answer goes to this target.
    Late(String),
    /// For somebody who is gone, or not known. The nick may be somebody
    /// else's.
    Gone,
}

/// What to send for a report, in this order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// One message with this value of [`TAG`].
    One(String),
    /// A batch of [`STREAM_BATCH`] for the workflow and the step.
    Stream(String, String, Vec<String>),
}

#[derive(Debug, Clone, Copy)]
struct Step {
    /// Clients see the ID of the workflow with this number: the plugin's own
    /// ID may be as long as an ID can get.
    number: usize,
    /// Whether it waits for approval.
    waits: bool,
}

#[derive(Debug)]
struct Live {
    /// The ID the plugin uses.
    id: String,
    /// The instance of the plugin that started it.
    instance: u64,
    /// The one clients see, which never comes twice.
    wire: String,
    /// Where it happens, as the plugin calls it.
    given: String,
    /// The same by the name that is right now, see [`Workflows::follow`].
    target: String,
    /// Whom it is for.
    place: Place,
    /// Whether that user or channel is gone.
    gone: bool,
    features: Vec<Feature>,
    asker: Option<Person>,
    /// The steps, by the ID the plugin uses.
    steps: HashMap<String, Step>,
    reports: usize,
    cancelled_by: Option<String>,
    touched: Instant,
}

/// A message to the bot that can start a workflow.
#[derive(Debug)]
struct Asked {
    msgid: String,
    /// The nick the plugin was told.
    nick: String,
    person: Person,
}

/// The unfinished workflows of one bot.
#[derive(Debug, Default)]
pub struct Workflows {
    live: Vec<Live>,
    asked: VecDeque<Asked>,
    ended: VecDeque<Ended>,
    /// The instance of the plugin that counts, see [`Report::instance`].
    instance: u64,
}

fn encode(value: &Value) -> String {
    STANDARD.encode(value.to_string())
}

impl Workflows {
    /// The plugin gets the message `msgid` of `person`, called `nick`, now. A
    /// workflow with it as `trigger` is theirs.
    pub fn asked(&mut self, msgid: &str, nick: &str, person: Person) {
        if self.asked.len() >= MAX_ASKED {
            self.asked.pop_front();
        }
        self.asked.push_back(Asked {
            msgid: msgid.to_owned(),
            nick: nick.to_owned(),
            person,
        });
    }

    /// Workflows for a user or a channel go with them, whatever they are called,
    /// and nowhere once they are gone.
    fn follow(&mut self, people: &dyn People) {
        for live in &mut self.live {
            match live.place.name(people, &live.given) {
                Some(name) => live.target = name,
                None => live.gone = true,
            }
        }
    }

    /// Remember whom the workflow was for.
    fn ended(&mut self, id: &str, instance: u64, given: &str, place: &Place) {
        if self.ended.len() >= MAX_ASKED {
            self.ended.pop_front();
        }
        self.ended.push_back(Ended {
            id: id.to_owned(),
            instance,
            given: given.to_owned(),
            place: place.clone(),
        });
    }

    /// Take a report of the plugin: where to send what. (Nothing, if the user
    /// it is for is gone.)
    ///
    /// # Errors
    ///
    /// Says why it is not sent.
    pub fn report(
        &mut self,
        report: &Report,
        people: &dyn People,
        wire: impl FnOnce() -> String,
    ) -> Result<(String, Vec<Out>), &'static str> {
        if report.instance < self.instance {
            return Err("the plugin was replaced since");
        }
        let at = self.live.iter().position(|w| w.id == report.workflow);
        if report.step.is_none() && report.state == State::Start {
            if at.is_some() {
                return Err("this workflow has started already");
            }
            let asker = report
                .trigger
                .as_ref()
                .and_then(|trigger| self.asked.iter().rev().find(|a| a.msgid == *trigger));
            let given = report.target.clone().unwrap_or_default();
            // Who asked may have another nick than the plugin was told.
            let place = match asker.filter(|a| a.nick.eq_ignore_ascii_case(&given)) {
                Some(asked) => Place::User(asked.person.uid.clone()),
                None => Place::of(people, &given)?,
            };
            let asker = asker.map(|a| a.person.clone());
            if self.live.len() >= MAX_LIVE {
                // The answer can come without the steps.
                self.ended(&report.workflow, report.instance, &given, &place);
                return Err("too many workflows at the same time");
            }
            let live = Live {
                id: report.workflow.clone(),
                instance: report.instance,
                wire: wire(),
                target: given.clone(),
                given,
                place,
                gone: false,
                features: report.features.clone(),
                asker,
                steps: HashMap::new(),
                reports: 0,
                cancelled_by: None,
                touched: Instant::now(),
            };
            let mut value = json!({"msg": "workflow", "id": live.wire, "state": State::Start});
            if let Some(object) = value.as_object_mut() {
                put(object, "name", report.name.as_ref());
                put(object, "trigger", report.trigger.as_ref());
                if !report.features.is_empty() {
                    object.insert("features".to_owned(), json!(report.features));
                }
            }
            self.live.push(live);
            self.follow(people);
            let live = self.live.last().ok_or("it is gone")?;
            return Ok(live.send(vec![Out::One(encode(&value))]));
        }
        let at = at.ok_or("there is no such unfinished workflow")?;
        self.follow(people);
        let live = &mut self.live[at];
        live.touched = Instant::now();
        let Some(step) = &report.step else {
            if matches!(
                report.state,
                State::Complete | State::Failed | State::Cancelled
            ) {
                let live = self.live.swap_remove(at);
                self.ended(&live.id, live.instance, &live.given, &live.place);
                return Ok(live.send(vec![Out::One(live.end(report.state))]));
            }
            live.count()?;
            let value = json!({"msg": "workflow", "id": live.wire, "state": report.state});
            return Ok(live.send(vec![Out::One(encode(&value))]));
        };
        let waits = report.state == State::PendingApproval;
        if waits && !live.features.contains(&Feature::Approval) {
            return Err("pending-approval needs a workflow with the feature approval");
        }
        live.count()?;
        let number = live
            .steps
            .get(step)
            .map_or(live.steps.len() + 1, |old| old.number);
        if number > MAX_STEPS {
            return Err("too many steps");
        }
        live.steps.insert(step.clone(), Step { number, waits });
        Ok(live.send(live.step(report, number)))
    }

    /// The bot's answer ends the workflow `id` in `target` that the same
    /// `instance` of the plugin started. `None` if there is
    /// no such workflow, and `target` is a channel.
    pub fn answered(
        &mut self,
        id: &str,
        target: &str,
        failed: bool,
        instance: u64,
        people: &dyn People,
    ) -> Option<Answer> {
        self.follow(people);
        let Some(at) = self.live.iter().position(|w| {
            w.id == id && w.instance == instance && w.given.eq_ignore_ascii_case(target)
        }) else {
            let before = self.ended.iter().rev().find(|w| {
                w.id == id && w.instance == instance && w.given.eq_ignore_ascii_case(target)
            });
            return match before {
                Some(w) => Some(
                    w.place
                        .name(people, &w.given)
                        .map_or(Answer::Gone, Answer::Late),
                ),
                None if matches!(people.id_of(target), Ok(None)) => None,
                // Who has the nick now need not be who asked.
                None => Some(Answer::Gone),
            };
        };
        let state = if failed {
            State::Failed
        } else {
            State::Complete
        };
        let live = self.live.swap_remove(at);
        self.ended(&live.id, live.instance, &live.given, &live.place);
        if live.gone {
            return Some(Answer::Gone);
        }
        Some(Answer::Ends {
            value: live.end(state),
            lost: live.end(State::Failed),
            target: live.target,
        })
    }

    /// End what was forgotten: each target with its value of [`TAG`].
    pub fn expire(&mut self, now: Instant, people: &dyn People) -> Vec<(String, String)> {
        self.end_if(people, |w| now.saturating_duration_since(w.touched) >= IDLE)
    }

    /// The plugin was replaced by `instance`: end what those before started.
    pub fn replaced(&mut self, instance: u64, people: &dyn People) -> Vec<(String, String)> {
        if instance <= self.instance {
            return Vec::new();
        }
        self.instance = instance;
        self.end_if(people, |w| w.instance < instance)
    }

    fn end_if(
        &mut self,
        people: &dyn People,
        over: impl Fn(&Live) -> bool,
    ) -> Vec<(String, String)> {
        self.follow(people);
        let (old, live) = std::mem::take(&mut self.live).into_iter().partition(over);
        self.live = live;
        let old: Vec<Live> = old;
        for live in &old {
            self.ended(&live.id, live.instance, &live.given, &live.place);
        }
        old.into_iter()
            .filter(|w| !w.gone)
            .map(|w| (w.target.clone(), w.end(State::Failed)))
            .collect()
    }

    /// Where the work happens that `signal` is about.
    #[must_use]
    pub fn place(&mut self, signal: &Signal, people: &dyn People) -> Option<&str> {
        self.follow(people);
        Some(self.find(signal)?.0.target.as_str())
    }

    fn find(&self, signal: &Signal) -> Option<(&Live, Option<String>)> {
        match signal.action {
            Verb::Cancel | Verb::Input => {
                let live = self.live.iter().find(|w| w.wire == signal.target)?;
                live.features
                    .contains(&Feature::Interactive)
                    .then_some((live, None))
            }
            Verb::Approve | Verb::Reject => self.live.iter().find_map(|w| {
                let number = signal.target.strip_prefix(&w.wire)?.strip_prefix('.')?;
                // Only while it waits.
                let (id, _) = w
                    .steps
                    .iter()
                    .find(|(_, step)| step.waits && step.number.to_string() == number)?;
                Some((w, Some(id.clone())))
            }),
        }
    }

    /// What the plugin gets of `signal`, if `person` may send it: the one who
    /// asked, and an operator of the channel for all but `input`. With the
    /// instance of the plugin it is for.
    pub fn signal(
        &mut self,
        signal: &Signal,
        nick: &str,
        person: &Person,
        operator: bool,
    ) -> Option<(u64, Value)> {
        let (live, step) = self.find(signal)?;
        let asked = live.asker.as_ref().is_some_and(|a| a.is(person));
        if !asked && (signal.action == Verb::Input || !operator) {
            return None;
        }
        let wire = live.wire.clone();
        let live = self.live.iter_mut().find(|w| w.wire == wire)?;
        live.touched = Instant::now();
        if let Some(step) = step.as_ref().and_then(|id| live.steps.get_mut(id)) {
            step.waits = false;
        }
        let action = match signal.action {
            Verb::Cancel => "cancel",
            Verb::Approve => "approve",
            Verb::Reject => "reject",
            Verb::Input => "input",
        };
        if matches!(signal.action, Verb::Cancel | Verb::Reject) {
            live.cancelled_by = Some(nick.to_owned());
        }
        let event = json!({
            "source": nick,
            "account": person.account,
            "operator": operator,
            "target": live.given,
            "action": action,
            "workflow": live.id,
            "step": step,
            "content": signal.content,
        });
        Some((live.instance, event))
    }
}

fn put<T: Serialize>(object: &mut Map<String, Value>, name: &str, value: Option<T>) {
    if let Some(value) = value {
        object.insert(name.to_owned(), json!(value));
    }
}

impl Live {
    /// Where to send `out`, if there still is somebody to send it to.
    fn send(&self, out: Vec<Out>) -> (String, Vec<Out>) {
        let out = if self.gone { Vec::new() } else { out };
        (self.target.clone(), out)
    }

    fn count(&mut self) -> Result<(), &'static str> {
        if self.reports >= MAX_REPORTS {
            return Err("too many reports about this workflow");
        }
        self.reports += 1;
        Ok(())
    }

    fn end(&self, state: State) -> String {
        let mut value = json!({"msg": "workflow", "id": self.wire, "state": state});
        if let Some(object) = value.as_object_mut()
            && state == State::Cancelled
        {
            put(object, "cancelled-by", self.cancelled_by.as_ref());
        }
        encode(&value)
    }

    fn step(&self, report: &Report, number: usize) -> Vec<Out> {
        let sid = format!("{}.{number}", self.wire);
        let base = |state: State| {
            let mut object = Map::new();
            put(&mut object, "msg", Some("step"));
            put(&mut object, "wid", Some(&self.wire));
            put(&mut object, "sid", Some(&sid));
            put(&mut object, "type", report.kind);
            put(&mut object, "state", Some(state));
            object
        };
        let mut last = base(report.state);
        put(&mut last, "tool", report.tool.as_ref());
        put(&mut last, "label", report.label.as_ref());
        if report.state == State::Cancelled {
            put(&mut last, "cancelled-by", self.cancelled_by.as_ref());
        }
        let Some(content) = &report.content else {
            return vec![Out::One(encode(&Value::Object(last)))];
        };
        let mut whole = last.clone();
        whole.insert("content".to_owned(), content.clone());
        let whole = Value::Object(whole);
        if whole.to_string().len() <= MAX_JSON {
            return vec![Out::One(encode(&whole))];
        }
        let mut out = Vec::new();
        let cut = match content.as_str().map(pieces) {
            Some((pieces, cut)) => {
                let values = pieces
                    .into_iter()
                    .map(|piece| {
                        let mut object = base(State::Running);
                        put(&mut object, "content", Some(piece));
                        encode(&Value::Object(object))
                    })
                    .collect();
                out.push(Out::Stream(self.wire.clone(), sid.clone(), values));
                cut
            }
            // Half an object is none.
            None => true,
        };
        if cut {
            put(&mut last, "truncated", Some(true));
        }
        out.push(Out::One(encode(&Value::Object(last))));
        out
    }
}

/// `text` in pieces that fit one message each, and whether some is missing.
fn pieces(text: &str) -> (Vec<&str>, bool) {
    let mut pieces = Vec::new();
    let mut rest = text;
    while !rest.is_empty() && pieces.len() < MAX_PIECES {
        let mut size = 0;
        let end = rest
            .char_indices()
            .find(|(_, c)| {
                // As JSON.
                size += match c {
                    '"' | '\\' => 2,
                    c if c.is_control() => 6,
                    c => c.len_utf8(),
                };
                size > PIECE_BYTES
            })
            .map_or(rest.len(), |(at, _)| at);
        let (piece, after) = rest.split_at(end);
        pieces.push(piece);
        rest = after;
    }
    (pieces, !rest.is_empty())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn decode(value: &str) -> Value {
        serde_json::from_slice(&STANDARD.decode(value).unwrap()).unwrap()
    }

    /// A single message; `null` for a batch.
    fn one(out: Option<&Out>) -> Value {
        match out {
            Some(Out::One(value)) => decode(value),
            _ => Value::Null,
        }
    }

    fn person(uid: &str, account: Option<&str>) -> Person {
        Person {
            uid: uid.to_owned(),
            account: account.map(str::to_owned),
        }
    }

    /// The users by nick and ID.
    struct Nicks(Vec<(&'static str, &'static str)>);

    impl People for Nicks {
        fn id_of(&self, target: &str) -> Result<Option<String>, &'static str> {
            if target.starts_with('#') {
                return Ok(None);
            }
            let user = self.0.iter().find(|(nick, _)| *nick == target);
            Ok(Some(user.ok_or("nobody has this nick")?.1.to_owned()))
        }

        fn nick_of(&self, uid: &str) -> Option<String> {
            let user = self.0.iter().find(|(_, id)| *id == uid)?;
            Some(user.0.to_owned())
        }
    }

    const NOBODY: Nicks = Nicks(Vec::new());

    fn started(features: &str) -> Workflows {
        let mut all = Workflows::default();
        all.asked("m1", "alice", person("1", Some("alice")));
        let start = format!(
            r##"{{"workflow":"w","state":"start","target":"#c","trigger":"m1","features":[{features}]}}"##
        );
        all.report(&Report::parse(&start).unwrap(), &NOBODY, || "W1".to_owned())
            .unwrap();
        all
    }

    fn send(all: &mut Workflows, json: &str) -> Result<Vec<Out>, &'static str> {
        all.report(&Report::parse(json).unwrap(), &NOBODY, String::new)
            .map(|(_, out)| out)
    }

    /// A new instance of the plugin ends the workflows of the one before, not
    /// its own, and what the old one still says comes too late.
    #[test]
    fn a_replaced_plugin_leaves_the_workflows_of_its_successor() {
        let mut all = Workflows::default();
        let start = |all: &mut Workflows, id: &str, instance| {
            let json = format!(r##"{{"workflow":"{id}","state":"start","target":"#c"}}"##);
            let report = Report {
                instance,
                ..Report::parse(&json).unwrap()
            };
            all.report(&report, &NOBODY, || id.to_owned()).map(|_| ())
        };
        start(&mut all, "old", 4).unwrap();
        start(&mut all, "new", 5).unwrap();
        let ended = all.replaced(5, &NOBODY);
        assert_eq!(ended.len(), 1);
        assert_eq!(decode(&ended[0].1)["id"], "old");
        assert_eq!(all.live.len(), 1);
        assert!(start(&mut all, "late", 4).is_err());
        start(&mut all, "next", 5).unwrap();
        // The same ID again is another workflow: the old answer does not end it.
        start(&mut all, "old", 5).unwrap();
        let mut answer = |id, instance| all.answered(id, "#c", false, instance, &NOBODY);
        assert!(matches!(answer("old", 4), Some(Answer::Late(_))));
        assert!(matches!(answer("old", 5), Some(Answer::Ends { .. })));
        // Nor is it taken for one to a workflow that is over.
        assert_eq!(answer("old", 3), None);
        assert!(matches!(answer("old", 5), Some(Answer::Late(_))));
    }

    fn signal(json: &Value) -> Option<Signal> {
        Signal::decode(&STANDARD.encode(json.to_string()))
    }

    #[test]
    fn our_tag_is_taken_out_and_others_stay() {
        assert_eq!(strip("+a=1;+draft/bot-tools=eA==;+b"), "+a=1;+b");
        assert_eq!(strip("+draft/bot-tools"), "");
        assert_eq!(strip("+draft/bot-tools-x=1"), "+draft/bot-tools-x=1");
        assert!(is_all("+draft/bot-tools=eA==;+draft/persist"));
        assert!(!is_all("+draft/bot-tools=eA==;+typing=active"));
        assert!(!is_all("+draft/persist"));
        assert!(!is_in("+x=+draft/bot-tools"));
    }

    #[test]
    fn a_report_has_to_make_sense() {
        for bad in [
            r##"{"workflow":"w","state":"start"}"##,
            r##"{"workflow":"w w","state":"start","target":"#c"}"##,
            r##"{"workflow":"w","state":"pending-approval"}"##,
            r##"{"workflow":"w","state":"complete","target":"#c"}"##,
            r##"{"workflow":"w","state":"running","content":"x"}"##,
            r##"{"workflow":"w","step":"s","state":"running"}"##,
            r##"{"workflow":"w","step":"s","state":"running","type":"tool-call"}"##,
            r##"{"workflow":"w","step":"s","state":"running","type":"tool-call","tool":"t","content":"x"}"##,
            r##"{"workflow":"w","step":"s","state":"running","type":"text","content":{}}"##,
            r##"{"workflow":"w","step":"s","state":"reasoning","type":"text"}"##,
            r##"{"workflow":"w","step":"s","state":"running","type":"text","label":"a\nb"}"##,
            r##"{"workflow":"w","step":"s","state":"running","type":"text","colour":"red"}"##,
        ] {
            assert!(Report::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_the_asker_and_operators_steer() {
        let mut all = started(r#""interactive""#);
        let cancel = signal(&json!({"msg":"action","action":"cancel","target":"W1"})).unwrap();
        let input =
            signal(&json!({"msg":"action","action":"input","target":"W1","content":"go"})).unwrap();
        let bob = person("2", None);
        assert_eq!(all.place(&cancel, &NOBODY), Some("#c"));
        assert_eq!(all.signal(&cancel, "bob", &bob, false), None);
        assert_eq!(all.signal(&input, "bob", &bob, true), None);
        let (_, event) = all.signal(&cancel, "bob", &bob, true).unwrap();
        assert_eq!(event["workflow"], "w");
        assert_eq!(event["operator"], true);
        // The same account on another connection is the same person.
        let again = person("9", Some("alice"));
        assert_eq!(
            all.signal(&input, "alice2", &again, false).unwrap().1["content"],
            "go"
        );
        // The bot need not know who cancelled it.
        let out = send(&mut all, r#"{"workflow":"w","state":"cancelled"}"#).unwrap();
        assert_eq!(one(out.first())["cancelled-by"], "bob");
        assert_eq!(all.place(&cancel, &NOBODY), None, "it is over");
    }

    #[test]
    fn no_account_is_not_the_same_account() {
        assert!(!person("1", None).is(&person("2", None)));
    }

    #[test]
    fn a_step_is_approved_once_and_only_while_it_waits() {
        let wait = r#"{"workflow":"w","step":"s","type":"tool-call","tool":"sh","state":"pending-approval"}"#;
        assert!(send(&mut started(r#""interactive""#), wait).is_err());
        let mut all = started(r#""approval""#);
        let alice = person("1", None);
        let yes = signal(&json!({"msg":"action","action":"approve","target":"W1.1"})).unwrap();
        assert!(all.signal(&yes, "alice", &alice, false).is_none());
        send(&mut all, wait).unwrap();
        let (_, event) = all.signal(&yes, "alice", &alice, false).unwrap();
        assert_eq!(
            (&event["action"], &event["step"]),
            (&json!("approve"), &json!("s"))
        );
        assert!(all.signal(&yes, "alice", &alice, false).is_none());
        // It never said that it can be cancelled.
        let cancel = signal(&json!({"msg":"action","action":"cancel","target":"W1"})).unwrap();
        assert!(all.signal(&cancel, "alice", &alice, false).is_none());
    }

    #[test]
    fn broken_signals_are_none() {
        for bad in [
            json!({"msg":"step","action":"cancel","target":"W1"}),
            json!({"msg":"action","action":"explode","target":"W1"}),
            json!({"msg":"action","action":"input","target":"W1"}),
            json!({"msg":"action","action":"input","target":"W1","content":"a\u{0}b"}),
            json!({"msg":"action","action":"input","target":"W1","content":"x".repeat(MAX_INPUT + 1)}),
            json!([1]),
        ] {
            assert_eq!(signal(&bad), None, "{bad}");
        }
        assert_eq!(Signal::decode("%%%"), None);
    }

    #[test]
    fn long_texts_come_in_pieces_and_long_objects_not_at_all() {
        let mut all = started("");
        let text = "ä\"\n".repeat(2000);
        let report = json!({"workflow":"w","step":"s".repeat(MAX_ID),"type":"text","state":"complete","content":text});
        let out = send(&mut all, &report.to_string()).unwrap();
        let (Some(Out::Stream(wid, sid, values)), last) = (out.first(), one(out.last())) else {
            unreachable!("{out:?}")
        };
        // Also with the longest ID of a step the batch can name it.
        assert_eq!((wid.as_str(), sid.as_str()), ("W1", "W1.1"));
        assert!(values.iter().all(|v| v.len() <= 4000));
        let joined: String = values
            .iter()
            .map(|v| decode(v)["content"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(joined, text);
        assert_eq!(last["state"], "complete");
        assert_eq!(last["truncated"], Value::Null);

        let report = json!({"workflow":"w","step":"s2","type":"text","state":"complete","content":"x".repeat(30_000)});
        let out = send(&mut all, &report.to_string()).unwrap();
        let last = one(out.last());
        assert_eq!(last["truncated"], true);

        let report = json!({"workflow":"w","step":"s3","type":"tool-call","tool":"t","state":"start","content":{"a":"x".repeat(5000)}});
        let out = send(&mut all, &report.to_string()).unwrap();
        assert_eq!(out.len(), 1);
        let only = one(out.first());
        assert_eq!(only["truncated"], true);
        assert_eq!(only["content"], Value::Null);
    }

    #[test]
    fn steps_reports_and_workflows_are_limited() {
        let mut all = started("");
        let step = |n: usize| {
            format!(r#"{{"workflow":"w","step":"s{n}","type":"text","state":"running"}}"#)
        };
        for n in 0..MAX_STEPS {
            send(&mut all, &step(n)).unwrap();
        }
        assert!(send(&mut all, &step(MAX_STEPS)).is_err());
        for _ in MAX_STEPS + 1..MAX_REPORTS {
            send(&mut all, &step(0)).unwrap();
        }
        assert!(send(&mut all, &step(0)).is_err());
        // The end always goes out.
        send(&mut all, r#"{"workflow":"w","state":"complete"}"#).unwrap();
        assert!(send(&mut all, r#"{"workflow":"w","state":"complete"}"#).is_err());
        let start = |n| format!(r##"{{"workflow":"w{n}","state":"start","target":"#c"}}"##);
        for n in 0..MAX_LIVE {
            send(&mut all, &start(n)).unwrap();
        }
        assert!(send(&mut all, &start(MAX_LIVE)).is_err());
    }

    #[test]
    fn a_forgotten_workflow_fails() {
        let mut all = started("");
        assert!(all.expire(Instant::now(), &NOBODY).is_empty());
        let ended = all.expire(Instant::now() + IDLE, &NOBODY);
        assert_eq!(ended.len(), 1);
        assert_eq!(ended[0].0, "#c");
        assert_eq!(decode(&ended[0].1)["state"], "failed");
        let late = Answer::Late("#c".to_owned());
        assert_eq!(all.answered("w", "#c", false, 0, &NOBODY), Some(late));
        assert_eq!(all.answered("never", "#c", false, 0, &NOBODY), None);
    }

    #[test]
    fn a_private_workflow_goes_with_its_user_and_to_nobody_else() {
        let start = r#"{"workflow":"w","state":"start","target":"alice","trigger":"m1"}"#;
        let running = r#"{"workflow":"w","state":"running"}"#;
        let send = |all: &mut Workflows, json: &str, now: &Nicks| {
            all.report(&Report::parse(json).unwrap(), now, || "W1".to_owned())
                .map(|(target, out)| (target, out.len()))
        };
        let to = |nick: &str| Ok((nick.to_owned(), 1));
        // Eve took the nick before the plugin even began.
        let swapped = Nicks(vec![("al", "1"), ("alice", "2")]);
        let gone = Nicks(vec![("alice", "2")]);
        let begin = |now: &Nicks| {
            let mut all = Workflows::default();
            all.asked("m1", "alice", person("1", None));
            assert_eq!(send(&mut all, start, now), to("al"));
            all
        };
        let mut all = begin(&swapped);
        assert_eq!(send(&mut all, running, &swapped), to("al"));
        // The plugin goes on using the name it was told.
        let Some(Answer::Ends { target, .. }) = all.answered("w", "alice", false, 0, &swapped)
        else {
            unreachable!()
        };
        assert_eq!(target, "al");

        let mut all = begin(&swapped);
        assert_eq!(send(&mut all, running, &gone).unwrap().1, 0);
        assert_eq!(
            all.answered("w", "alice", false, 0, &gone),
            Some(Answer::Gone)
        );
        let mut all = begin(&swapped);
        assert_eq!(all.expire(Instant::now() + IDLE, &gone), []);
        // A late answer goes to nobody else, either, however it ended.
        assert_eq!(
            all.answered("w", "alice", false, 0, &gone),
            Some(Answer::Gone)
        );
        let late = Some(Answer::Late("al".to_owned()));
        assert_eq!(all.answered("w", "alice", false, 0, &swapped), late);
        let mut all = begin(&swapped);
        let done = r#"{"workflow":"w","state":"complete"}"#;
        assert_eq!(send(&mut all, done, &swapped), to("al"));
        assert_eq!(all.answered("w", "alice", false, 0, &swapped), late);
        let mut all = begin(&swapped);
        all.answered("w", "alice", false, 0, &swapped);
        assert_eq!(all.answered("w", "alice", false, 0, &swapped), late);
        let unknown = all.answered("x", "alice", false, 0, &swapped);
        assert_eq!(unknown, Some(Answer::Gone));
        // Nor that of a workflow for which there was no room.
        let mut all = Workflows::default();
        all.asked("m1", "alice", person("1", None));
        for n in 0..MAX_LIVE {
            let other = format!(r##"{{"workflow":"o{n}","state":"start","target":"#c"}}"##);
            send(&mut all, &other, &swapped).unwrap();
        }
        assert!(send(&mut all, start, &swapped).is_err());
        assert_eq!(all.answered("w", "alice", false, 0, &swapped), late);

        // Without a message that started it, for who has the nick then.
        let mut all = Workflows::default();
        assert_eq!(send(&mut all, start, &gone), to("alice"));
        assert_eq!(send(&mut all, running, &swapped), to("alice"));
        assert!(send(&mut Workflows::default(), start, &NOBODY).is_err());
    }
}
