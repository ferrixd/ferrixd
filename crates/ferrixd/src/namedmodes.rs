//! Modes with names (`draft/named-modes`): `+moderated` instead of `+m`.
//!
//! Inside the server, and between servers, a mode is its letter. The names
//! are for clients: `PROP` is turned into the same change that `MODE` makes,
//! and a `MODE` line into a `PROP` line for those with the capability.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::state::BOOL_MODES;

/// The type of a mode in `RPL_CHMODELIST` and `RPL_UMODELIST`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A list, such as the bans.
    List = 1,
    /// Has a parameter, also when it is taken away.
    Param = 2,
    /// Has a parameter when it is set.
    ParamWhenSet = 3,
    /// On or off.
    Flag = 4,
    /// A rank of a member.
    Prefix = 5,
}

/// One mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamedMode {
    /// Its name, with the vendor if the specification does not define it.
    pub name: &'static str,
    /// Its letter in `MODE`.
    pub letter: char,
    /// What kind of mode it is.
    pub kind: Kind,
}

const fn mode(name: &'static str, letter: char, kind: Kind) -> NamedMode {
    NamedMode { name, letter, kind }
}

/// The channel modes that are not in [`BOOL_MODES`], which has the others.
const CHANNEL: &[NamedMode] = &[
    mode("op", 'o', Kind::Prefix),
    mode("voice", 'v', Kind::Prefix),
    mode("ban", 'b', Kind::List),
    mode("banex", 'e', Kind::List),
    mode("invex", 'I', Kind::List),
    mode("key", 'k', Kind::Param),
    mode("limit", 'l', Kind::ParamWhenSet),
];

const USER: &[NamedMode] = &[
    mode("invisible", 'i', Kind::Flag),
    mode("oper", 'o', Kind::Flag),
    mode("snomask", 's', Kind::ParamWhenSet),
    mode("wallops", 'w', Kind::Flag),
    mode("bot", crate::command::BOT_UMODE, Kind::Flag),
    mode(
        "obsidianirc/regonlymsg",
        crate::command::ONLY_ACCOUNTS_UMODE,
        Kind::Flag,
    ),
];

/// The name of a ban with an end. It is no mode of its own, but a way to write
/// one: `+obsidianirc/timedban=60:<mask>` is `+ban=~t:60:<mask>`, and it is
/// shown and listed as `ban`.
const TIMED: &str = "obsidianirc/timedban";

/// Our own names; clients may leave this out.
const VENDOR: &str = "ferrix.chat/";

/// All modes of channels, or of users.
pub fn modes(channel: bool) -> impl Iterator<Item = NamedMode> {
    let flags = BOOL_MODES.iter().filter(move |_| channel);
    if channel { CHANNEL } else { USER }
        .iter()
        .copied()
        .chain(flags.map(|m| mode(m.name, m.letter, Kind::Flag)))
}

/// The mode with a letter.
#[must_use]
pub fn by_letter(channel: bool, letter: char) -> Option<NamedMode> {
    modes(channel).find(|m| m.letter == letter)
}

/// The mode with a name.
#[must_use]
pub fn by_name(channel: bool, name: &str) -> Option<NamedMode> {
    modes(channel).find(|m| m.name == name || m.name.strip_prefix(VENDOR) == Some(name))
}

/// The entries of `RPL_CHMODELIST` or `RPL_UMODELIST`.
#[must_use]
pub fn advertised(channel: bool) -> Vec<String> {
    let timed = channel.then(|| format!("{}:{TIMED}", Kind::List as u8));
    modes(channel)
        .map(|m| format!("{}:{}={}", m.kind as u8, m.name, m.letter))
        .chain(timed)
        .collect()
}

/// Why a part of a `PROP` command is not taken.
#[derive(Debug, PartialEq, Eq)]
pub enum Problem<'a> {
    /// No mode has this name.
    Unknown(&'a str),
    /// The mode needs a parameter.
    NeedsParameter(&'a str),
    /// It is no list, and there is neither `+` nor `-`.
    NeedsSign(&'a str),
}

/// What a `PROP` command asks for.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Request<'a> {
    /// The letters of the lists to show.
    pub lists: Vec<char>,
    /// The change as in `MODE`: `+mb-k`. Empty if there is none.
    pub flags: String,
    /// The parameters of the change.
    pub args: Vec<Cow<'a, str>>,
    /// What cannot be done.
    pub problems: Vec<Problem<'a>>,
}

impl<'a> Request<'a> {
    /// Read the parameters after the target.
    #[must_use]
    pub fn read(channel: bool, params: &[&'a str]) -> Self {
        let mut request = Self::default();
        // Clients may put several into the last parameter.
        for item in params.iter().flat_map(|p| p.split(' ')) {
            if item.is_empty() {
                continue;
            }
            let (sign, item) = match item.as_bytes()[0] {
                b'+' => ('+', &item[1..]),
                b'-' => ('-', &item[1..]),
                _ => (' ', item),
            };
            let (name, param) = match item.split_once('=') {
                Some((name, param)) => (name, Some(param)),
                None => (item, None),
            };
            let timed = channel && name == TIMED;
            let Some(mode) = by_name(channel, if timed { "ban" } else { name }) else {
                request.problems.push(Problem::Unknown(name));
                continue;
            };
            if sign == ' ' {
                if mode.kind == Kind::List {
                    // (Once is enough.)
                    if !request.lists.contains(&mode.letter) {
                        request.lists.push(mode.letter);
                    }
                } else {
                    request.problems.push(Problem::NeedsSign(name));
                }
                continue;
            }
            let param = param.filter(|p| !p.is_empty());
            let adding = sign == '+';
            let takes = match mode.kind {
                Kind::Prefix | Kind::List | Kind::Param => true,
                Kind::ParamWhenSet => adding,
                Kind::Flag => false,
            };
            // The key can be taken away without saying it, and `+snomask`
            // means all topics.
            let optional = (mode.kind == Kind::Param && !adding) || !channel;
            match param.filter(|_| takes) {
                Some(param) if timed => {
                    let mask = format!("{}{param}", crate::timedban::PREFIX);
                    request.args.push(mask.into());
                }
                Some(param) => request.args.push(param.into()),
                None if takes && !optional => {
                    request.problems.push(Problem::NeedsParameter(name));
                    continue;
                }
                None => {}
            }
            request.flags.push(sign);
            request.flags.push(mode.letter);
        }
        request
    }
}

/// Most changes in a `PROP` line: a message has 15 parameters.
pub const MAX_ITEMS: usize = 14;

/// The `PROP` line for the body of a `MODE` line, `:source MODE target …`.
/// `None` if it is something else, or cannot be said with names in one line: a
/// client with the capability has to understand `MODE`, too.
#[must_use]
pub fn from_mode(body: &str) -> Option<String> {
    let mut words = body.split(' ');
    let source = words.next()?;
    if words.next()? != "MODE" {
        return None;
    }
    let target = words.next()?;
    let channel = target.starts_with(['#', '&', '+']);
    let flags = words.next()?;
    let mut out = format!("{source} PROP {target}");
    let (mut sign, mut items) = ('+', 0);
    for letter in flags.trim_start_matches(':').chars() {
        if matches!(letter, '+' | '-') {
            sign = letter;
            continue;
        }
        let mode = by_letter(channel, letter)?;
        items += 1;
        let _ = write!(out, " {sign}{}", mode.name);
        let takes = match mode.kind {
            Kind::Prefix | Kind::List | Kind::Param => true,
            Kind::ParamWhenSet => sign == '+',
            Kind::Flag => false,
        };
        if takes && let Some(param) = words.next() {
            let _ = write!(out, "={}", param.trim_start_matches(':'));
        }
    }
    let fits = out.len() <= crate::cap::MAX_LINE - 2;
    (fits && (1..=MAX_ITEMS).contains(&items)).then_some(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn every_mode_has_one_name() {
        for channel in [true, false] {
            let all: Vec<NamedMode> = modes(channel).collect();
            for mode in &all {
                assert_eq!(by_letter(channel, mode.letter), Some(*mode));
                assert_eq!(by_name(channel, mode.name), Some(*mode));
                let word = mode.name.rsplit('/').next().unwrap();
                assert!(
                    word.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
                    "{word}"
                );
            }
        }
        assert_eq!(by_name(true, "quiet").unwrap().letter, 'q');
        assert_eq!(by_name(true, "obsidianirc/noctcp"), None);
        assert!(advertised(true).contains(&"5:op=o".to_owned()));
        assert!(advertised(true).contains(&"4:noctcp=C".to_owned()));
        assert!(advertised(true).contains(&"4:ferrix.chat/nolinkpreviews=W".to_owned()));
        assert!(advertised(true).contains(&"4:ferrix.chat/encrypted=E".to_owned()));
        assert!(advertised(true).contains(&"4:obsidianirc/regonlyspeak=M".to_owned()));
        assert!(advertised(true).contains(&"4:obsidianirc/nocolor=c".to_owned()));
        assert!(advertised(false).contains(&"3:snomask=s".to_owned()));
        assert!(advertised(false).contains(&"4:obsidianirc/regonlymsg=R".to_owned()));
        assert!(advertised(true).contains(&"1:obsidianirc/timedban".to_owned()));
        assert!(!advertised(false).iter().any(|m| m.contains("timedban")));
    }

    #[test]
    fn a_request_is_what_mode_does() {
        let r = Request::read(
            true,
            &[
                "+moderated",
                "-key",
                "+ban=*!*@a=b",
                "-limit=5",
                "+op",
                "secret",
                "+nonsense=1 invex invex",
            ],
        );
        assert_eq!(r.flags, "+m-k+b-l");
        assert_eq!(r.args, ["*!*@a=b"]);
        assert_eq!(r.lists, ['I']);
        assert_eq!(
            r.problems,
            [
                Problem::NeedsParameter("op"),
                Problem::NeedsSign("secret"),
                Problem::Unknown("nonsense"),
            ]
        );
        let r = Request::read(
            true,
            &[
                "+obsidianirc/timedban=5:x",
                "-obsidianirc/timedban=5:x",
                "obsidianirc/timedban",
                "+obsidianirc/timedban",
            ],
        );
        assert_eq!(r.flags, "+b-b");
        assert_eq!(r.args, ["~t:5:x", "~t:5:x"]);
        assert_eq!(r.lists, ['b']);
        assert_eq!(
            r.problems,
            [Problem::NeedsParameter("obsidianirc/timedban")]
        );
        let r = Request::read(false, &["+obsidianirc/timedban=5:x"]);
        assert_eq!(r.problems, [Problem::Unknown("obsidianirc/timedban")]);
        let r = Request::read(false, &["+snomask", "-bot=x"]);
        assert_eq!((r.flags.as_str(), r.args.len()), ("+s-B", 0));
        assert_eq!(Request::read(true, &["", "+", "="]).problems.len(), 2);
    }

    #[test]
    fn a_mode_line_becomes_a_prop_line() {
        let same = |mode: &str, prop: &str| assert_eq!(from_mode(mode).as_deref(), Some(prop));
        same(
            ":a!b@c MODE #x +kbb-tk pw *!*@a *!*@b *",
            ":a!b@c PROP #x +key=pw +ban=*!*@a +ban=*!*@b -topiclock -key=*",
        );
        same(
            ":s MODE &x +a-l",
            ":s PROP &x +ferrix.chat/anonymous -limit",
        );
        same(":s MODE bob :+o", ":s PROP bob +oper");
        for other in [
            ":s MODE #x +Z",
            ":s MODE #x",
            ":s MODE #x +",
            ":s MODE #x +mmmmmmmmmmmmmmm",
            ":s PRIVMSG #x +m",
        ] {
            assert_eq!(from_mode(other), None, "{other}");
        }
        // The names make it longer than a message can be: it stays `MODE`.
        let bans = |len| {
            format!(
                ":srv MODE #x +bbbbbb{}",
                format!(" {}", "x".repeat(len)).repeat(6)
            )
        };
        assert_eq!(from_mode(&bans(77)).map(|l| l.len()), Some(510));
        assert!(bans(78).len() < 510);
        assert_eq!(from_mode(&bans(78)), None);
    }
}
