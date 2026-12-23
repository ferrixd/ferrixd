//! Mask matching for bans (channel `+b`, server K- and D-Lines), operator
//! hosts and `SILENCE`.
//!
//! Masks use `*` (matches any run, including empty) and `?` (matches exactly one
//! character). [`matches`] is ASCII-case-insensitive, which is correct for the
//! `user@host` portion. A mask that names people goes through [`matches_user`]
//! instead: it folds the nick with the network's casemapping, and reads an
//! address range (`*!*@192.0.2.0/24`) in the host as one.

use std::net::IpAddr;

use crate::casemap::CaseMapping;

/// An address range in CIDR notation, or one address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cidr {
    base: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Parse `192.0.2.0/24`, `2001:db8::/32` or a plain address. An
    /// IPv4-mapped range means the IPv4 one.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let (addr, prefix) = match text.split_once('/') {
            Some((addr, bits)) if !bits.is_empty() && bits.bytes().all(|b| b.is_ascii_digit()) => {
                (addr, Some(bits.parse::<u8>().ok()?))
            }
            Some(_) => return None,
            None => (text, None),
        };
        let addr: IpAddr = addr.parse().ok()?;
        let width = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(width);
        if prefix > width {
            return None;
        }
        match addr.to_canonical() {
            base if base.is_ipv4() && addr.is_ipv6() => (prefix >= 96).then(|| Self {
                base,
                prefix: prefix - 96,
            }),
            base => Some(Self { base, prefix }),
        }
    }

    /// Whether `ip` lies in the range.
    #[must_use]
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.base, ip.to_canonical()) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                let shift = 32 - u32::from(self.prefix);
                (u32::from(a) ^ u32::from(b))
                    .checked_shr(shift)
                    .unwrap_or(0)
                    == 0
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                let shift = 128 - u32::from(self.prefix);
                (u128::from(a) ^ u128::from(b))
                    .checked_shr(shift)
                    .unwrap_or(0)
                    == 0
            }
            _ => false,
        }
    }

    /// Whether it is a range of IPv4 addresses.
    #[must_use]
    pub fn is_ipv4(&self) -> bool {
        self.base.is_ipv4()
    }

    /// How many leading bits are fixed (0 matches every address of its
    /// family).
    #[must_use]
    pub fn prefix(&self) -> u8 {
        self.prefix
    }
}

/// An address as the server shows and compares it: IPv4 as IPv4, also when it
/// arrived on a dual-stack socket (`::ffff:192.0.2.1`), and never with a
/// leading colon, which would end the parameters of an IRC line.
#[must_use]
pub fn ip_text(ip: IpAddr) -> String {
    let text = ip.to_canonical().to_string();
    if text.starts_with(':') {
        format!("0{text}")
    } else {
        text
    }
}

/// Match an address against a pattern: a CIDR range, an address in any
/// notation, or a glob on its text.
#[must_use]
pub fn matches_ip(pattern: &str, ip: &str) -> bool {
    if let (Some(range), Ok(ip)) = (Cidr::parse(pattern), ip.parse::<IpAddr>()) {
        return range.contains(ip);
    }
    matches(pattern, ip)
}

/// Match a `nick!user@host` mask against a user. The nick is folded with the
/// network's casemapping, so that under `rfc1459` a mask on `a[b]` also stops
/// `a{b}`: to the network they are one nick. A host that is an address range
/// or an address is compared as one.
#[must_use]
pub fn matches_user(mask: &str, hostmask: &str, casemapping: CaseMapping) -> bool {
    let (Some((mask_nick, mask_rest)), Some((nick, rest))) =
        (mask.split_once('!'), hostmask.split_once('!'))
    else {
        return matches(mask, hostmask);
    };
    if let (Some((mask_user, mask_host)), Some((user, host))) =
        (mask_rest.rsplit_once('@'), rest.rsplit_once('@'))
        && let Some(range) = Cidr::parse(mask_host)
    {
        return host.parse().is_ok_and(|ip| range.contains(ip))
            && matches(mask_user, user)
            && matches(&casemapping.fold(mask_nick), &casemapping.fold(nick));
    }
    match casemapping {
        // Whole, not in parts: a `*` may span the separators.
        CaseMapping::Ascii => matches(mask, hostmask),
        CaseMapping::Rfc1459 => matches(
            &format!("{}!{mask_rest}", casemapping.fold(mask_nick)),
            &format!("{}!{rest}", casemapping.fold(nick)),
        ),
    }
}

/// Whether the host of a mask looks like an address range but is none
/// (`10.0.0.0/33`, `10.*/8`): it would be stored and never match.
#[must_use]
pub fn has_invalid_range(mask: &str) -> bool {
    if mask.starts_with('~') && !mask.starts_with("~m:") {
        return false;
    }
    let host = mask.rsplit_once('@').map_or(mask, |(_, host)| host);
    let Some((addr, bits)) = host.rsplit_once('/') else {
        return false;
    };
    // A cloak such as `user/alice` is no range.
    !bits.is_empty()
        && bits.bytes().all(|b| b.is_ascii_digit())
        && !addr.is_empty()
        && addr
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || matches!(b, b'.' | b':' | b'*' | b'?'))
        && Cidr::parse(host).is_none()
}

/// Match `text` against glob `pattern`. Case-insensitive (ASCII).
///
/// Uses the classic linear-time backtracking algorithm (no recursion, no
/// allocation beyond the char vectors), so a hostile pattern cannot blow the
/// stack or hang.
#[must_use]
pub fn matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || eq_ci(p[pi], t[ti])) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star {
            // Backtrack: let the last `*` swallow one more character.
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn eq_ci(a: char, b: char) -> bool {
    a.eq_ignore_ascii_case(&b)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn literal_and_case() {
        assert!(matches("abc", "abc"));
        assert!(matches("AbC", "aBc"));
        assert!(!matches("abc", "abd"));
    }

    #[test]
    fn wildcards() {
        assert!(matches("*", ""));
        assert!(matches("*", "anything"));
        assert!(matches("a*c", "ac"));
        assert!(matches("a*c", "abbbc"));
        assert!(!matches("a*c", "abbb"));
        assert!(matches("a?c", "abc"));
        assert!(!matches("a?c", "ac"));
    }

    #[test]
    fn hostmask_patterns() {
        assert!(matches("*!*@1.2.3.4", "nick!user@1.2.3.4"));
        assert!(matches("bad*!*@*", "badguy!x@host"));
        assert!(!matches("*!*@1.2.3.4", "nick!user@1.2.3.5"));
        assert!(matches("*!*@*.evil.example", "n!u@host.evil.example"));
    }

    #[test]
    fn rfc1459_folds_the_nick_only() {
        let rfc = CaseMapping::Rfc1459;
        for (a, b) in [("a[b]", "a{b}"), ("a\\b", "a|b"), ("A[", "a{")] {
            let (mask, user) = (format!("{a}!*@*"), format!("{b}!u@h"));
            assert!(matches_user(&mask, &user, rfc), "{a} {b}");
            let (mask, user) = (format!("{b}!*@*"), format!("{a}!u@h"));
            assert!(matches_user(&mask, &user, rfc), "{b} {a}");
        }
        assert!(!matches_user("a[b]!*@*", "a{b}!u@h", CaseMapping::Ascii));
        assert!(!matches_user("*!u[@*", "a!u{@h", rfc));
        assert!(matches_user("*", "a!u@h", rfc));
        assert!(matches_user("*!*@*", "a!u@h", rfc));
    }

    #[test]
    fn address_ranges() {
        let ascii = CaseMapping::Ascii;
        assert!(matches_user("*!*@192.0.2.0/24", "a!u@192.0.2.77", ascii));
        assert!(!matches_user("*!*@192.0.2.0/24", "a!u@192.0.3.77", ascii));
        assert!(!matches_user("b!*@192.0.2.0/24", "a!u@192.0.2.77", ascii));
        assert!(matches_user(
            "*!*@2001:db8::/32",
            "a!u@2001:db8:1::1",
            ascii
        ));
        assert!(!matches_user("*!*@2001:db8::/32", "a!u@2001:db9::1", ascii));
        assert!(!matches_user("*!*@0.0.0.0/0", "a!u@cloak.example", ascii));
        assert!(matches_ip("10.0.0.0/8", "10.9.9.9"));
        assert!(matches_ip("0.0.0.0/0", "10.9.9.9"));
        assert!(!matches_ip("0.0.0.0/0", "2001:db8::1"));
        assert!(matches_ip("2001:DB8:0::1", "2001:db8::1"));
        assert!(matches_ip("10.9.*", "10.9.9.9"));
        assert!(matches_ip("::ffff:10.0.0.0/104", "10.9.9.9"));
        assert!(Cidr::parse("10.0.0.0/33").is_none());
        assert!(Cidr::parse("10.0.0.0/+8").is_none());
        assert!(Cidr::parse("10.0.0.0/").is_none());
    }

    #[test]
    fn a_range_that_cannot_match_is_recognised() {
        for bad in ["*!*@10.0.0.0/33", "10.*/8", "*!*@2001:db8::/129"] {
            assert!(has_invalid_range(bad), "{bad}");
        }
        for good in [
            "*!*@10.0.0.0/8",
            "*!*@user/alice",
            "*!*@project/1",
            "*!*@h",
            "~a:x/9",
        ] {
            assert!(!has_invalid_range(good), "{good}");
        }
    }

    #[test]
    fn addresses_are_shown_as_ipv4_and_without_a_leading_colon() {
        let show = |s: &str| ip_text(s.parse().unwrap());
        assert_eq!(show("::ffff:192.0.2.1"), "192.0.2.1");
        assert_eq!(show("::1"), "0::1");
        assert_eq!(show("2001:db8::1"), "2001:db8::1");
        assert!(show("::1").parse::<IpAddr>().is_ok());
    }

    #[test]
    fn trailing_stars_and_backtrack() {
        assert!(matches("a*", "a"));
        assert!(matches("*a*b*", "xxaxxbxx"));
        assert!(!matches("*a*b*c", "xxaxxbxx"));
    }
}
