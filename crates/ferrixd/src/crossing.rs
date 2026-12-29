//! Topic and mode changes that cross on a link.
//!
//! Two servers may change the same setting at the same time: one sets
//! `+l 10` while the other's `+l 20` is on its way to it. Each then applies
//! the other's change last, and they disagree for good. So a server keeps
//! what it told a peer until the peer has seen it (it answers the `PING` that
//! follows), and notices when a change of the same setting arrives before
//! that. One side of every link, the one where the smallest SID of the network
//! is, then tells the other what it has now (see
//! [`crate::state::Server::settle_crossed`]).

use std::collections::VecDeque;

use crate::s2s::LinkMessage;

/// What the token of our `PING`s begins with. No SID or server name does.
const TOKEN: &str = "settings:";

/// Changes kept for a peer that does not answer. The oldest go first: they
/// are the ones it has most likely seen.
const MAX_CHANGES: usize = 4096;

/// A setting of a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    Topic,
    /// A mode without entries: a flag, the key or the limit.
    Mode(char),
    /// An entry of a list, or a member's status.
    Entry(char, String),
}

impl Setting {
    /// Whether the two are one setting. Masks match without regard to case,
    /// so each server may have its own spelling of an entry.
    #[must_use]
    pub fn is(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Entry(list, mask), Self::Entry(other_list, other_mask)) => {
                list == other_list && mask.eq_ignore_ascii_case(other_mask)
            }
            _ => self == other,
        }
    }
}

/// A setting and what a change made of it.
pub type Change = (Setting, String);

/// What a link message changes of its channel's topic and modes.
#[must_use]
pub fn changes_of(msg: &LinkMessage) -> Vec<Change> {
    match msg {
        LinkMessage::Stopic {
            set_by,
            set_at,
            text,
            ..
        } => vec![(Setting::Topic, format!("{set_at} {set_by} {text}"))],
        LinkMessage::Smode {
            source,
            flags,
            args,
            ..
        } => match without_defaults(flags, args).filter(|_| source == "*") {
            Some((flags, args)) => mode_changes(&flags, args),
            None => mode_changes(flags, args),
        },
        _ => Vec::new(),
    }
}

/// An argument more than the modes of an `SMODE` with source `*` take: the `+n` and `+t` in it
/// are what every new channel starts with, and nobody has set them. A server
/// before 1.17 sees the modes alone.
pub const DEFAULTS: &str = "*";

/// The modes of an `SMODE` somebody has set, if it says of others that nobody
/// did (see [`DEFAULTS`]).
#[must_use]
pub fn without_defaults<'a>(flags: &str, args: &'a [String]) -> Option<(String, &'a [String])> {
    let mut sign = '+';
    let mut taken = 0;
    for c in flags.chars() {
        match c {
            '+' | '-' => sign = c,
            'o' | 'v' | 'b' | 'e' | 'I' => taken += 1,
            'k' | 'l' if sign == '+' => taken += 1,
            _ => {}
        }
    }
    let (set, more) = args.split_at_checked(taken)?;
    (more == [DEFAULTS]).then(|| (flags.replace(['n', 't'], ""), set))
}

/// The modes of an `SMODE` without those of members (`o` and `v`).
#[must_use]
pub fn without_status(flags: &str, args: &[String]) -> (String, Vec<String>) {
    let (mut kept, mut kept_args) = (String::new(), Vec::new());
    let mut args = args.iter();
    let mut sign = '+';
    for c in flags.chars() {
        let takes = match c {
            '+' | '-' => {
                sign = c;
                false
            }
            'o' | 'v' | 'b' | 'e' | 'I' => true,
            'k' | 'l' => sign == '+',
            _ => false,
        };
        let arg = if takes { args.next() } else { None };
        if !matches!(c, 'o' | 'v') {
            kept.push(c);
            kept_args.extend(arg.cloned());
        }
    }
    (kept, kept_args)
}

/// The changes of a mode string in wire form.
fn mode_changes(flags: &str, args: &[String]) -> Vec<Change> {
    let mut changes = Vec::new();
    let mut args = args.iter();
    let mut sign = '+';
    for c in flags.chars() {
        match c {
            '+' | '-' => sign = c,
            'o' | 'v' | 'b' | 'e' | 'I' => {
                let Some(arg) = args.next() else { continue };
                changes.push((Setting::Entry(c, arg.clone()), sign.to_string()));
            }
            'k' | 'l' if sign == '+' => {
                let Some(arg) = args.next() else { continue };
                changes.push((Setting::Mode(c), format!("+{arg}")));
            }
            _ => changes.push((Setting::Mode(c), sign.to_string())),
        }
    }
    changes
}

/// What a peer was told and has not confirmed to have seen.
#[derive(Debug, Default)]
pub struct Unseen {
    /// The number of the last change.
    last: u64,
    /// The number of the last change the `PING` on its way covers.
    asked: Option<u64>,
    /// Number, channel and change, oldest first.
    changes: VecDeque<(u64, String, Change)>,
    /// The peer has seen our burst.
    burst_seen: bool,
}

impl Unseen {
    /// The peer was told `changes` of `channel`.
    pub fn told(&mut self, channel: &str, changes: Vec<Change>) {
        for change in changes {
            self.last += 1;
            self.changes
                .push_back((self.last, channel.to_owned(), change));
        }
        while self.changes.len() > MAX_CHANGES {
            self.changes.pop_front();
        }
    }

    /// The token to ask the peer with whether it has seen all it was told,
    /// unless there is nothing to ask or a question is on its way. Say
    /// [`Self::asked`] once it is.
    #[must_use]
    pub fn question(&self) -> Option<String> {
        (self.asked.is_none() && !self.changes.is_empty()).then(|| format!("{TOKEN}{}", self.last))
    }

    /// The [`Self::question`] is on its way.
    pub fn asked(&mut self) {
        self.asked = Some(self.last);
    }

    /// The peer answered `token`.
    pub fn answered(&mut self, token: &str) {
        let seen = token.strip_prefix(TOKEN).and_then(|n| n.parse().ok());
        if let Some(seen) = seen
            && self.asked == Some(seen)
        {
            self.asked = None;
            self.changes.retain(|(number, ..)| *number > seen);
        }
    }

    /// The peer has seen our burst.
    pub fn burst_seen(&mut self) {
        self.burst_seen = true;
    }

    /// Whether the peer has seen our burst, so what it says now is said after
    /// that.
    #[must_use]
    pub fn has_seen_burst(&self) -> bool {
        self.burst_seen
    }

    /// Which of the peer's `changes` of a channel (`is_it` knows its names, as
    /// each server has its own spelling) crossed one of ours that
    /// made something else of the same setting. Until it has seen our burst,
    /// all of them may have crossed what the burst says, unless they are from
    /// a burst (`merged`): both sides merge those alike.
    #[must_use]
    pub fn crossed(
        &self,
        is_it: impl Fn(&str) -> bool,
        changes: Vec<Change>,
        merged: bool,
    ) -> Vec<Setting> {
        let crossed = |(setting, value): &Change| {
            (!merged && !self.burst_seen)
                || self.changes.iter().any(|(_, channel, (ours, made))| {
                    ours.is(setting) && made != value && is_it(channel)
                })
        };
        let mut settings: Vec<Setting> = Vec::new();
        for change in changes.into_iter().filter(crossed) {
            if !settings.iter().any(|s| s.is(&change.0)) {
                settings.push(change.0);
            }
        }
        settings
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn modes(flags: &str, args: &[&str]) -> Vec<Change> {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        mode_changes(flags, &args)
    }

    /// A link whose burst is over.
    fn settled() -> Unseen {
        let mut unseen = Unseen::default();
        unseen.burst_seen();
        unseen
    }

    #[test]
    fn a_mode_string_is_read_with_the_arguments_it_takes() {
        let entry = |c, arg: &str| Setting::Entry(c, arg.to_owned());
        assert_eq!(
            modes("+lk-lk+b-o+s", &["5", "key", "*!*@h", "2BB1"]),
            vec![
                (Setting::Mode('l'), "+5".to_owned()),
                (Setting::Mode('k'), "+key".to_owned()),
                (Setting::Mode('l'), "-".to_owned()),
                (Setting::Mode('k'), "-".to_owned()),
                (entry('b', "*!*@h"), "+".to_owned()),
                (entry('o', "2BB1"), "-".to_owned()),
                (Setting::Mode('s'), "+".to_owned()),
            ]
        );
        // Missing arguments change nothing.
        assert_eq!(modes("+lbk", &[]), vec![]);
    }

    #[test]
    fn modes_without_those_of_members() {
        let args = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
        for (flags, given, kept, left) in [
            ("+nob-kv", &["1", "x!*@*", "2"][..], "+nb-k", &["x!*@*"][..]),
            ("+olk-l", &["1", "5", "key"], "+lk-l", &["5", "key"]),
            ("+ov", &["1", "2"], "+", &[]),
            ("+b", &[], "+b", &[]),
        ] {
            let expected = (kept.to_owned(), args(left));
            assert_eq!(without_status(flags, &args(given)), expected, "{flags}");
        }
    }

    #[test]
    fn defaults_nobody_has_set_change_nothing() {
        let read = |flags: &str, args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let set = without_defaults(flags, &args);
            set.map(|(flags, args)| (flags, args.join(" ")))
        };
        let set = |flags: &str, args: &str| Some((flags.to_owned(), args.to_owned()));
        assert_eq!(read("+nt", &["*"]), set("+", ""));
        assert_eq!(read("+mntlk", &["5", "key", "*"]), set("+mlk", "5 key"));
        assert_eq!(read("+nt-kl", &["*"]), set("+-kl", ""));
        assert_eq!(read("+b", &["*", "*"]), set("+b", "*"));
        // Not one more than they take, or something else.
        for (flags, args) in [
            ("+nt", &[][..]),
            ("+ntk", &["*"]),
            ("+b", &["*"]),
            ("+nto", &["2BB1"]),
            ("+nt", &["x"]),
            ("+nt", &["*", "*"]),
            ("+lk", &["5"]),
        ] {
            assert_eq!(read(flags, args), None, "{flags} {args:?}");
        }
        let told = |source: &str, args: &[&str]| {
            changes_of(&LinkMessage::Smode {
                channel: "#a".to_owned(),
                source: source.to_owned(),
                ts: 1,
                flags: "+mn".to_owned(),
                args: args.iter().map(|a| (*a).to_owned()).collect(),
            })
        };
        assert_eq!(told("*", &["*"]), modes("+m", &[]));
        assert_eq!(told("*", &[]), modes("+mn", &[]));
        // Whoever changes a mode has set it.
        assert_eq!(told("2BB1", &["*"]), modes("+mn", &[]));
    }

    #[test]
    fn only_another_value_of_the_same_setting_crosses() {
        let mut unseen = settled();
        unseen.told("#a", modes("+lb", &["5", "x"]));
        let crossed = |channel: &str, flags: &str, args: &[&str]| {
            unseen.crossed(|on| on == channel, modes(flags, args), false)
        };
        assert_eq!(crossed("#a", "+l", &["6"]), vec![Setting::Mode('l')]);
        assert_eq!(crossed("#a", "-l", &[]), vec![Setting::Mode('l')]);
        assert_eq!(
            crossed("#a", "-b", &["x"]),
            vec![Setting::Entry('b', "x".to_owned())]
        );
        assert_eq!(
            crossed("#a", "-bb", &["X", "x"]),
            vec![Setting::Entry('b', "X".to_owned())],
            "another spelling"
        );
        assert!(crossed("#a", "+l", &["5"]).is_empty(), "the same value");
        assert!(crossed("#a", "+k", &["6"]).is_empty(), "another mode");
        assert!(crossed("#a", "-b", &["y"]).is_empty(), "another entry");
        assert!(crossed("#a", "-e", &["x"]).is_empty(), "another list");
        assert!(crossed("#b", "+l", &["6"]).is_empty(), "another channel");
    }

    /// Set and taken back: the last value is the peer's too, but the one
    /// before is still to reach it.
    #[test]
    fn any_change_on_its_way_counts_not_just_the_last() {
        let mut unseen = settled();
        unseen.told("#a", modes("-s", &[]));
        unseen.told("#a", modes("+s", &[]));
        assert_eq!(
            unseen.crossed(|on| on == "#a", modes("+s", &[]), false),
            vec![Setting::Mode('s')]
        );
    }

    #[test]
    fn one_question_at_a_time_covers_what_was_told_before_it() {
        let mut unseen = settled();
        assert_eq!(unseen.question(), None, "nothing to ask");
        unseen.told("#a", modes("+s", &[]));
        let first = unseen.question().unwrap();
        assert_eq!(unseen.question(), Some(first.clone()), "not asked yet");
        unseen.asked();
        unseen.told("#a", modes("+m", &[]));
        assert_eq!(unseen.question(), None);
        let crossed = |unseen: &Unseen, flags: &str| {
            !unseen
                .crossed(|on| on == "#a", modes(flags, &[]), false)
                .is_empty()
        };
        // An answer to something else says nothing.
        for other in ["s2.test", "settings:7", "settings:", "settings:x"] {
            unseen.answered(other);
            assert_eq!(unseen.question(), None, "{other}");
        }
        assert!(crossed(&unseen, "-s"));

        unseen.answered(&first);
        let second = unseen.question().unwrap();
        unseen.asked();
        assert!(!crossed(&unseen, "-s"), "seen");
        assert!(crossed(&unseen, "-m"), "told after the question");
        // The old answer again does not count for the new question.
        unseen.answered(&first);
        assert!(crossed(&unseen, "-m"));
        unseen.answered(&second);
        assert!(!crossed(&unseen, "-m"));
        assert_eq!(unseen.question(), None);
    }

    #[test]
    fn a_change_made_before_our_burst_was_seen_may_have_crossed_it() {
        let mut unseen = Unseen::default();
        let change = || modes("-l", &[]);
        assert_eq!(
            unseen.crossed(|on| on == "#a", change(), false),
            vec![Setting::Mode('l')]
        );
        assert!(unseen.crossed(|on| on == "#a", change(), true).is_empty());
        unseen.burst_seen();
        assert!(unseen.crossed(|on| on == "#a", change(), false).is_empty());
    }

    #[test]
    fn a_peer_that_never_answers_does_not_fill_the_memory() {
        let mut unseen = settled();
        for n in 0..MAX_CHANGES + 10 {
            unseen.told("#a", modes("+l", &[&n.to_string()]));
        }
        assert_eq!(unseen.changes.len(), MAX_CHANGES);
        let last = MAX_CHANGES + 9;
        assert_eq!(unseen.changes.back().unwrap().2.1, format!("+{last}"));
    }
}
