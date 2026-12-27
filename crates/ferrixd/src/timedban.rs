//! Bans, mutes and exceptions of channels that end by themselves:
//! `~t:<minutes>:<mask>`.
//!
//! The server turns the minutes into the time of the end, and that is how the
//! entry stands in the list and travels to other servers:
//! `~t:2027-01-31T18:00:00Z:nick!*@*`. So the end is the same everywhere,
//! whenever and by which way a server learns of the entry, and after a
//! restart. To a server that does not know this, it is the mask of nobody.

use crate::state::{MUTE_PREFIX, format_server_time, now_unix, parse_server_time};

/// What starts a mask with an end.
pub const PREFIX: &str = "~t:";
/// Another way to write [`PREFIX`], known from `UnrealIRCd`.
const LONG_PREFIX: &str = "~time:";

/// The longest time, in minutes: ten years.
const MAX_MINUTES: u64 = 10 * 366 * 24 * 60;

/// Length of `2027-01-31T18:00:00Z`.
const TIME_BYTES: usize = 20;

/// The end of a list entry (Unix seconds) and the mask that ends.
#[must_use]
pub fn split(entry: &str) -> Option<(u64, &str)> {
    let rest = entry.strip_prefix(PREFIX)?;
    let (time, rest) = rest.split_at_checked(TIME_BYTES)?;
    if !time.ends_with('Z') {
        return None;
    }
    let end = parse_server_time(time)? / 1000;
    Some((end, rest.strip_prefix(':')?))
}

/// The mask of a list entry, whether it has an end or not.
#[must_use]
pub fn mask(entry: &str) -> &str {
    split(entry).map_or(entry, |(_, mask)| mask)
}

/// When a list entry ends; one without an end comes last.
#[must_use]
pub fn end(entry: &str) -> u64 {
    split(entry).map_or(u64::MAX, |(end, _)| end)
}

/// The mask of a list entry while it counts, `None` once it has ended.
#[must_use]
pub fn in_force(entry: &str) -> Option<&str> {
    match split(entry) {
        Some((end, _)) if end <= now_unix() => None,
        Some((_, mask)) => Some(mask),
        None => Some(entry),
    }
}

/// `mask` with an end (Unix seconds).
#[must_use]
pub fn with_end(end: u64, mask: &str) -> String {
    let time = format_server_time(end * 1000);
    format!("{PREFIX}{}Z:{mask}", &time[..TIME_BYTES - 1])
}

/// Read what a user writes: `~t:<minutes>:<mask>`, or a time as in the list.
/// `None` if it has no end at all.
///
/// # Errors
///
/// If the time cannot be read, is too far away or, for an entry to be added,
/// over; or if no mask follows.
pub fn read(raw: &str, adding: bool) -> Option<Result<String, String>> {
    let rest = raw
        .strip_prefix(PREFIX)
        .or_else(|| raw.strip_prefix(LONG_PREFIX))?;
    let now = now_unix();
    let read = || {
        let (end, inner) = match split(&format!("{PREFIX}{rest}")) {
            Some((end, inner)) => (end, inner.to_owned()),
            None => {
                let (minutes, inner) = rest.split_once(':')?;
                let digits = minutes.bytes().all(|b| b.is_ascii_digit());
                let minutes: u64 = minutes.parse().ok().filter(|_| digits)?;
                (now + minutes.min(MAX_MINUTES + 1) * 60, inner.to_owned())
            }
        };
        let known = !adding || (now + 1..=now + MAX_MINUTES * 60).contains(&end);
        // (It is the outermost: a mute that ends, not a muted end.)
        let bare = inner.strip_prefix(MUTE_PREFIX).unwrap_or(&inner);
        let nested = [PREFIX, LONG_PREFIX].iter().any(|p| bare.starts_with(p));
        (known && !bare.is_empty() && !nested)
            .then(|| with_end(end, &crate::command::normalize_ban_mask(&inner)))
    };
    Some(
        read().ok_or_else(|| {
            format!("Invalid end: ~t:<minutes>:<mask>, at most {MAX_MINUTES} minutes")
        }),
    )
}

/// Whether `raw`, a mask after `~m:`, has an end in the wrong place.
#[must_use]
pub fn is_inside(raw: &str) -> bool {
    raw.strip_prefix(MUTE_PREFIX)
        .is_some_and(|inner| inner.starts_with(PREFIX) || inner.starts_with(LONG_PREFIX))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_end_is_a_time_in_the_list() {
        let entry = with_end(1_801_418_400, "~m:bob!*@*");
        assert_eq!(entry, "~t:2027-01-31T18:00:00Z:~m:bob!*@*");
        assert_eq!(split(&entry), Some((1_801_418_400, "~m:bob!*@*")));
        assert_eq!((mask(&entry), mask("a!*@*")), ("~m:bob!*@*", "a!*@*"));
        assert!(end(&entry) < end("a!*@*"));
        for other in [
            "~t:60:bob!*@*",
            "~t:2027-01-31T18:00:00Z",
            "~t:2027-01-31T18:00:00.000Z:bob",
            "~t:2027-13-31T18:00:00Z:bob",
            "~t:2027-01-31T18:00:00é:bob",
            "~t:",
            "~a:bob",
        ] {
            assert_eq!(split(other), None, "{other}");
        }
    }

    #[test]
    fn an_entry_counts_until_its_end() {
        let now = now_unix();
        assert_eq!(in_force(&with_end(now + 60, "a!*@*")), Some("a!*@*"));
        assert_eq!(in_force(&with_end(now, "a!*@*")), None);
        assert_eq!(in_force("a!*@*"), Some("a!*@*"));
    }

    #[test]
    fn minutes_become_an_end() {
        let now = now_unix();
        for (raw, minutes, mask) in [
            ("~t:60:bob", 60, "bob!*@*"),
            ("~time:1:*!*@h", 1, "*!*@h"),
            ("~t:5:~m:evil.example", 5, "~m:*!*@evil.example"),
            ("~t:5:~a:bob", 5, "~a:bob"),
            ("~t:5270400:2001:db8::1", 5_270_400, "*!*@2001:db8::1"),
        ] {
            let entry = read(raw, true).unwrap().unwrap();
            let (end, inner) = split(&entry).unwrap();
            let expected = now + minutes * 60;
            assert!((expected..=expected + 2).contains(&end), "{raw}: {entry}");
            assert_eq!(inner, mask);
            // As it stands in the list, it can be given again.
            assert_eq!(read(&entry, true).unwrap().unwrap(), entry);
        }
        for raw in [
            "~t:",
            "~t:60",
            "~t:60:",
            "~t:60:~m:",
            "~t::bob",
            "~t:0:bob",
            "~t:-5:bob",
            "~t:+5:bob",
            "~t:5m:bob",
            "~t:5270401:bob",
            "~t:99999999999999999999:bob",
            "~t:18446744073709551615:bob",
            "~t:60:~t:60:bob",
            "~t:60:~m:~t:60:bob",
            "~t:2020-01-31T18:00:00Z:bob",
            "~t:9999-01-31T18:00:00Z:bob",
        ] {
            assert!(read(raw, true).unwrap().is_err(), "{raw}");
        }
        // What is over can still be taken away.
        assert!(read("~t:2020-01-31T18:00:00Z:bob", false).unwrap().is_ok());
        assert_eq!(read("~m:bob", true), None);
        assert!(is_inside("~m:~t:60:bob") && !is_inside("~m:bob"));
    }
}
