//! Server bans: K-Lines (`user@host` on this server), G-Lines (the same for
//! the whole network) and D-Lines (addresses, checked at the connection).
//!
//! Every ban exists once per kind and mask. The entries of a plugin are kept
//! apart from those of the operators, because one of them can end without the
//! other. A ban may have an end, and with `[persistence]` the bans that were
//! set at runtime are back after a restart. Bans of the configuration file
//! are not stored: the file is their store.

use std::time::Duration;

use crate::mask::Cidr;
use crate::state::{ClientEntry, GLINE_BY_SETTER, Server, now_unix};

/// The setter of the bans in the configuration file. (With a space, so it is
/// no nick: the bans of an operator called `config` are none of these.)
pub const CONFIG_SETTER: &str = "configuration file";

/// Longest duration of a ban; more than that is meant to be permanent.
const MAX_DURATION_SECS: u64 = 10 * 365 * 86_400;

/// The kind of a server ban.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BanKind {
    /// A `nick!user@host` mask on this server.
    Kline,
    /// A `nick!user@host` mask on the whole network.
    Gline,
    /// An address, a range or a glob on addresses, on this server.
    Dline,
}

impl BanKind {
    /// The name in the control protocol and the database.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Kline => "kline",
            Self::Gline => "gline",
            Self::Dline => "dline",
        }
    }

    /// The name operators read.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Kline => "K-Line",
            Self::Gline => "G-Line",
            Self::Dline => "D-Line",
        }
    }

    /// The kind called `name` ([`BanKind::as_str`]).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        [Self::Kline, Self::Gline, Self::Dline]
            .into_iter()
            .find(|kind| kind.as_str() == name)
    }
}

/// One server ban.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerBan {
    /// What it applies to.
    pub kind: BanKind,
    /// The `nick!user@host` mask, or the address mask of a D-Line.
    pub mask: String,
    /// The reason shown to the banned user.
    pub reason: String,
    /// Who set the ban.
    pub set_by: String,
    /// When it was set (Unix seconds).
    pub set_at: u64,
    /// When it ends (Unix seconds); `None`: when it is removed.
    pub expires_at: Option<u64>,
    /// Set on this server. The end of a G-Line is announced by the server
    /// it was set on.
    pub local: bool,
}

impl ServerBan {
    /// Whether the ban still applies at `now` (Unix seconds).
    #[must_use]
    pub fn active(&self, now: u64) -> bool {
        self.expires_at.is_none_or(|end| end > now)
    }

    /// `reason (set by X, ends in 2h 5m)`, for `STATS`.
    #[must_use]
    pub fn describe(&self, now: u64) -> String {
        let end = self.expires_at.map_or_else(String::new, |end| {
            format!(", ends in {}", duration_text(end.saturating_sub(now)))
        });
        format!("{} (set by {}{end})", self.reason, self.set_by)
    }

    /// What identifies the entry: its kind, its mask in one case, and the
    /// plugin that owns it (empty for everybody else).
    #[must_use]
    pub fn key(&self) -> (BanKind, String, String) {
        let owner = if self.set_by.starts_with("plugin:") || self.set_by == CONFIG_SETTER {
            self.set_by.clone()
        } else {
            String::new()
        };
        (self.kind, self.mask.to_ascii_lowercase(), owner)
    }
}

/// A ban as it was asked for: `[-force] [<duration>] <mask>`, and the rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BanRequest<'a> {
    /// Apply it even if it is too wide.
    pub force: bool,
    /// Seconds until it ends.
    pub duration: Option<u64>,
    /// The mask, as typed.
    pub mask: &'a str,
    /// What follows the mask.
    pub rest: &'a [&'a str],
}

/// Read the arguments of `KLINE`, `GLINE`, `DLINE` and `bans add`. `None`
/// when no mask is given; a lone duration is none.
#[must_use]
pub fn parse_request<'a>(mut args: &'a [&'a str]) -> Option<BanRequest<'a>> {
    let mut force = false;
    if let Some((first, rest)) = args.split_first()
        && first.eq_ignore_ascii_case("-force")
    {
        force = true;
        args = rest;
    }
    let mut duration = None;
    if let Some((first, rest)) = args.split_first()
        && let Some(secs) = parse_duration(first)
    {
        duration = (secs > 0).then_some(secs);
        args = rest;
    }
    let (mask, rest) = args.split_first()?;
    Some(BanRequest {
        force,
        duration,
        mask,
        rest,
    })
}

/// A duration: minutes (`90`), or numbers with a unit (`1d12h`; `s`, `m`,
/// `h`, `d`, `w`). In seconds, at most ten years.
#[must_use]
pub fn parse_duration(text: &str) -> Option<u64> {
    if !text.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    if text.bytes().all(|b| b.is_ascii_digit()) {
        let minutes: u64 = text.parse().unwrap_or(u64::MAX);
        return Some(minutes.saturating_mul(60).min(MAX_DURATION_SECS));
    }
    let mut total: u64 = 0;
    let mut number: Option<u64> = None;
    for c in text.chars() {
        if let Some(digit) = c.to_digit(10) {
            let value = number.unwrap_or(0).saturating_mul(10);
            number = Some(value.saturating_add(u64::from(digit)));
            continue;
        }
        let unit = match c.to_ascii_lowercase() {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            'w' => 7 * 86_400,
            _ => return None,
        };
        total = total.saturating_add(number.take()?.saturating_mul(unit));
    }
    // A number without a unit after one with a unit (`1d5`) is a typing
    // error, not five of something.
    number.is_none().then(|| total.min(MAX_DURATION_SECS))
}

/// `secs` in its two largest units: `3d 4h`, `5m 10s`, `0s`.
#[must_use]
pub fn duration_text(secs: u64) -> String {
    let parts = [
        (secs / 86_400, 'd'),
        (secs / 3600 % 24, 'h'),
        (secs / 60 % 60, 'm'),
        (secs % 60, 's'),
    ];
    let text: Vec<String> = parts
        .iter()
        .skip_while(|(n, _)| *n == 0)
        .take(2)
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n}{unit}"))
        .collect();
    if text.is_empty() {
        "0s".to_owned()
    } else {
        text.join(" ")
    }
}

/// The form a ban is stored in, or why the mask cannot be one.
///
/// # Errors
///
/// A text for the operator: a mask with a space, an address range that is
/// none, or a user mask where an address is needed.
pub fn normalize(kind: BanKind, raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("A ban mask is one word without spaces".to_owned());
    }
    if parse_duration(raw).is_some() && Cidr::parse(raw).is_none() {
        return Err(format!(
            "{raw} is a duration, not a mask; the mask comes after it"
        ));
    }
    if crate::mask::has_invalid_range(raw) {
        return Err(format!("{raw} is not a valid address range"));
    }
    if kind != BanKind::Dline {
        return Ok(crate::command::normalize_ban_mask(raw));
    }
    let address_like = raw
        .bytes()
        .all(|b| b.is_ascii_hexdigit() || matches!(b, b'.' | b':' | b'*' | b'?' | b'/'));
    if !address_like || (raw.contains('/') && Cidr::parse(raw).is_none()) {
        return Err(format!(
            "{raw} is not an address; a D-Line takes 192.0.2.7, 192.0.2.0/24, 2001:db8::/32 or 192.0.2.*"
        ));
    }
    Ok(raw.to_owned())
}

/// Whether a (normalised) mask matches everybody, or nearly: nothing but
/// wildcards, or an address range that covers a large part of the internet.
#[must_use]
pub fn is_too_wide(kind: BanKind, mask: &str) -> bool {
    let wild = |part: &str| {
        part.contains('*')
            && part
                .bytes()
                .all(|b| matches!(b, b'*' | b'?' | b'.' | b':' | b'!' | b'@'))
    };
    let wide_range = |part: &str| {
        Cidr::parse(part).is_some_and(|range| {
            // A /8 of IPv4 is the largest block anybody holds; one of IPv6
            // is a /19.
            range.prefix() < if range.is_ipv4() { 8 } else { 16 }
        })
    };
    if kind == BanKind::Dline {
        return wild(mask) || wide_range(mask);
    }
    if wild(mask) {
        return true;
    }
    match mask.rsplit_once('@') {
        Some((who, host)) => wild(who) && wide_range(host),
        None => false,
    }
}

/// The outcome of [`Server::place_ban`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    /// The mask was banned before; the entry was replaced.
    pub replaced: bool,
    /// Local users it disconnected.
    pub affected: usize,
}

impl Server {
    /// Check a ban somebody asks for. Returns the mask to use.
    ///
    /// # Errors
    ///
    /// Why it is refused, as a text for the operator. A mask that hits
    /// everybody, most users or `operator` needs `force`.
    pub fn check_ban(
        &self,
        kind: BanKind,
        request: &BanRequest<'_>,
        operator: Option<&ClientEntry>,
    ) -> Result<String, String> {
        let mask = normalize(kind, request.mask)?;
        if request.force {
            return Ok(mask);
        }
        let hint = "add -force before the mask if you mean it";
        if is_too_wide(kind, &mask) {
            return Err(format!("{mask} matches everybody; {hint}"));
        }
        if operator.is_some_and(|me| self.ban_hits(kind, &mask, me)) {
            return Err(format!("{mask} matches yourself; {hint}"));
        }
        let clients = self.clients_snapshot();
        let hit = clients
            .iter()
            .filter(|c| self.ban_hits(kind, &mask, c))
            .count();
        // Of a handful of users, more than half is nothing special.
        if hit >= 5 && hit * 2 > clients.len() {
            return Err(format!(
                "{mask} matches {hit} of {} users; {hint}",
                clients.len()
            ));
        }
        Ok(mask)
    }

    /// Whether a ban on `mask` applies to `client`.
    fn ban_hits(&self, kind: BanKind, mask: &str, client: &ClientEntry) -> bool {
        let ip = client.data.lock().real_ip.clone();
        client
            .ban_masks()
            .iter()
            .any(|hostmask| self.ban_applies(kind, mask, hostmask, &ip))
    }

    fn ban_applies(&self, kind: BanKind, mask: &str, hostmask: &str, ip: &str) -> bool {
        match kind {
            BanKind::Dline => crate::mask::matches_ip(mask, ip),
            BanKind::Kline | BanKind::Gline => self.user_matches(mask, hostmask),
        }
    }

    /// Set a ban, disconnect whom it matches and, for a G-Line, tell the
    /// network. `mask` comes from [`Server::check_ban`] or [`normalize`].
    pub fn place_ban(
        &self,
        kind: BanKind,
        mask: &str,
        reason: &str,
        set_by: &str,
        duration: Option<u64>,
    ) -> Placed {
        let now = now_unix();
        let ban = ServerBan {
            kind,
            mask: mask.to_owned(),
            reason: reason.to_owned(),
            set_by: set_by.to_owned(),
            set_at: now,
            expires_at: duration.map(|secs| now.saturating_add(secs)),
            local: true,
        };
        if kind == BanKind::Gline {
            self.propagate_gline(true, mask, set_by, reason);
            if let Some(end) = ban.expires_at {
                self.propagate_gline_end(mask, set_by, end);
            }
        }
        let replaced = self.store_ban(ban);
        let affected = self.enforce_ban(kind, mask, &format!("{}d: {reason}", kind.label()));
        Placed { replaced, affected }
    }

    /// Remember `ban` in place of an entry with the same key. Returns
    /// whether there was one.
    pub fn store_ban(&self, ban: ServerBan) -> bool {
        let mut bans = self.bans.lock();
        if ban.set_by != CONFIG_SETTER
            && let Some(store) = self.chanreg_store()
        {
            store.save_ban(&ban);
        }
        let key = ban.key();
        match bans.iter_mut().find(|b| b.key() == key) {
            Some(slot) => {
                *slot = ban;
                true
            }
            None => {
                bans.push(ban);
                false
            }
        }
    }

    /// Remove the bans `select` picks. Returns them.
    pub fn remove_bans(&self, select: impl Fn(&ServerBan) -> bool) -> Vec<ServerBan> {
        let mut bans = self.bans.lock();
        let removed: Vec<ServerBan> = bans.extract_if(.., |b| select(b)).collect();
        if let Some(store) = self.chanreg_store() {
            for ban in &removed {
                store.delete_ban(ban);
            }
        }
        removed
    }

    /// Remove the bans of `kind` on `mask`, whoever set them. A G-Line is
    /// removed on the whole network, also when this server has none.
    pub fn lift_ban(&self, kind: BanKind, mask: &str, by: &str) -> bool {
        let removed = self.remove_bans(|b| b.kind == kind && b.mask.eq_ignore_ascii_case(mask));
        if kind == BanKind::Gline {
            // In the spelling it was set in: other servers may compare it
            // exactly.
            for ban in &removed {
                if ban.mask != mask {
                    self.propagate_gline(false, &ban.mask, by, "");
                }
            }
            self.propagate_gline(false, mask, by, "");
        }
        !removed.is_empty()
    }

    /// The bans in force, of one kind or all, oldest first.
    #[must_use]
    pub fn bans_snapshot(&self, kind: Option<BanKind>) -> Vec<ServerBan> {
        let now = now_unix();
        self.bans
            .lock()
            .iter()
            .filter(|b| b.active(now) && kind.is_none_or(|k| b.kind == k))
            .cloned()
            .collect()
    }

    /// The K- or G-Line on a user, if there is one.
    #[must_use]
    pub fn user_ban(&self, hostmask: &str) -> Option<ServerBan> {
        let now = now_unix();
        self.bans
            .lock()
            .iter()
            .find(|b| {
                b.kind != BanKind::Dline && b.active(now) && self.user_matches(&b.mask, hostmask)
            })
            .cloned()
    }

    /// The ban reason if `hostmask` (`nick!user@host`) matches a K- or
    /// G-Line.
    #[must_use]
    pub fn matches_kline(&self, hostmask: &str) -> Option<String> {
        self.user_ban(hostmask).map(|b| b.reason)
    }

    /// The ban reason if `ip` matches a D-Line.
    #[must_use]
    pub fn matches_dline(&self, ip: &str) -> Option<String> {
        let now = now_unix();
        self.bans
            .lock()
            .iter()
            .find(|b| {
                b.kind == BanKind::Dline && b.active(now) && crate::mask::matches_ip(&b.mask, ip)
            })
            .map(|b| b.reason.clone())
    }

    /// Disconnect every local client a ban on `mask` applies to. Returns how
    /// many there were.
    pub fn enforce_ban(&self, kind: BanKind, mask: &str, reason: &str) -> usize {
        let mut count = 0;
        for entry in self.clients_snapshot() {
            if self.ban_hits(kind, mask, &entry) {
                entry.request_kill(reason);
                count += 1;
            }
        }
        count
    }

    /// Replace the bans of the configuration file. Those set at runtime
    /// stay.
    pub fn set_config_bans(&self, configured: &[crate::config::BanConfig]) {
        self.remove_bans(|b| b.set_by == CONFIG_SETTER);
        for ban in configured {
            self.store_ban(ServerBan {
                kind: BanKind::Kline,
                mask: crate::command::normalize_ban_mask(&ban.mask),
                reason: ban.reason.clone(),
                set_by: CONFIG_SETTER.to_owned(),
                set_at: now_unix(),
                expires_at: None,
                local: true,
            });
        }
    }

    /// Restore the stored bans at startup.
    pub fn restore_bans(&self, stored: Vec<ServerBan>) {
        self.bans.lock().extend(stored);
        self.expire_bans();
    }

    /// Drop the bans that ended. Returns them. Servers before 1.16 do not
    /// know when a G-Line ends, so the server it was set on tells the
    /// network.
    pub fn expire_bans(&self) -> Vec<ServerBan> {
        let now = now_unix();
        let ended = self.remove_bans(|b| !b.active(now));
        for ban in &ended {
            if ban.kind == BanKind::Gline && ban.local {
                self.propagate_gline(false, &ban.mask, &ban.set_by, GLINE_BY_SETTER);
            }
        }
        ended
    }

    /// Apply a G-Line, or the removal of one, that a peer announced.
    pub fn remote_gline(&self, add: bool, mask: &str, set_by: &str, reason: &str) {
        if add {
            self.store_ban(ServerBan {
                kind: BanKind::Gline,
                mask: mask.to_owned(),
                reason: reason.to_owned(),
                set_by: set_by.to_owned(),
                set_at: now_unix(),
                expires_at: None,
                local: false,
            });
            self.enforce_ban(BanKind::Gline, mask, &format!("G-Lined: {reason}"));
            return;
        }
        // One setter's entry ended; another setter's G-Line on the mask
        // (and any local K-Line) stays.
        let only = (reason == GLINE_BY_SETTER).then_some(set_by);
        self.remove_bans(|b| {
            b.kind == BanKind::Gline
                && b.mask.eq_ignore_ascii_case(mask)
                && only.is_none_or(|setter| b.set_by == setter)
        });
    }

    /// A peer announced when the G-Line `set_by` set on `mask` ends.
    pub fn remote_gline_end(&self, mask: &str, set_by: &str, expires_at: u64) {
        let ban = self
            .bans
            .lock()
            .iter()
            .find(|b| {
                b.kind == BanKind::Gline
                    && b.set_by == set_by
                    && b.mask.eq_ignore_ascii_case(mask)
                    && !b.local
            })
            .cloned();
        if let Some(ban) = ban {
            self.store_ban(ServerBan {
                expires_at: Some(expires_at),
                ..ban
            });
        }
    }

    fn propagate_gline_end(&self, mask: &str, set_by: &str, expires_at: u64) {
        let msg = crate::s2s::LinkMessage::SbanEnd {
            mask: mask.to_owned(),
            set_by: set_by.to_owned(),
            expires_at,
        };
        self.propagate_to_links(&msg.to_line());
    }

    /// Set a K-Line without an end; nobody is disconnected.
    pub fn add_kline(&self, mask: String, reason: String, set_by: String) {
        self.store_plain(BanKind::Kline, mask, reason, set_by);
    }

    /// Set a D-Line without an end; nobody is disconnected.
    pub fn add_dline(&self, mask: String, reason: String, set_by: String) {
        self.store_plain(BanKind::Dline, mask, reason, set_by);
    }

    fn store_plain(&self, kind: BanKind, mask: String, reason: String, set_by: String) {
        self.store_ban(ServerBan {
            kind,
            mask,
            reason,
            set_by,
            set_at: now_unix(),
            expires_at: None,
            local: true,
        });
    }
}

/// The end of a ban as part of a reply: ` for 1h`, or nothing.
#[must_use]
pub fn for_text(duration: Option<u64>) -> String {
    duration.map_or_else(String::new, |secs| {
        format!(
            " for {}",
            duration_text(Duration::from_secs(secs).as_secs())
        )
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        for (text, secs) in [
            ("0", Some(0)),
            ("60", Some(3600)),
            ("90s", Some(90)),
            ("1d12h", Some(129_600)),
            ("2W", Some(1_209_600)),
            ("99999999999999999999999", Some(MAX_DURATION_SECS)),
            ("1d5", None),
            ("d", None),
            ("1x", None),
            ("", None),
            ("192.0.2.1", None),
            ("10*!*@*", None),
        ] {
            assert_eq!(parse_duration(text), secs, "{text}");
        }
        for (secs, text) in [
            (0, "0s"),
            (59, "59s"),
            (3600, "1h"),
            (3_660, "1h 1m"),
            (90_061, "1d 1h"),
            (86_460, "1d"),
        ] {
            assert_eq!(duration_text(secs), text);
        }
    }

    #[test]
    fn a_request_is_read_in_order() {
        let read = |args: &[&str]| {
            parse_request(args).map(|r| (r.force, r.duration, r.mask.to_owned(), r.rest.len()))
        };
        assert_eq!(read(&["a!*@*"]), Some((false, None, "a!*@*".into(), 0)));
        assert_eq!(
            read(&["-force", "1h", "*", "why"]),
            Some((true, Some(3600), "*".into(), 1))
        );
        assert_eq!(read(&["0", "a", "why"]), Some((false, None, "a".into(), 1)));
        assert_eq!(read(&["60"]), None);
        assert_eq!(read(&["-force"]), None);
        assert_eq!(read(&[]), None);
    }

    #[test]
    fn masks_that_cannot_match_are_refused() {
        use BanKind::{Dline, Kline};
        for (kind, mask) in [
            (Kline, "*!*@192.0.2.0/33"),
            (Kline, "10.*/8"),
            (Kline, "two words"),
            (Kline, "1d"),
            (Dline, "192.0.2.0/33"),
            (Dline, "*!*@192.0.2.1"),
            (Dline, "host.example"),
            (Dline, ""),
        ] {
            assert!(normalize(kind, mask).is_err(), "{mask}");
        }
        assert_eq!(normalize(Kline, "*@h").unwrap(), "*!*@h");
        assert_eq!(normalize(Kline, "nick").unwrap(), "nick!*@*");
        for host in ["evil.example", "192.0.2.0/24", "192.0.2.*", "2001:db8::/32"] {
            assert_eq!(normalize(Kline, host).unwrap(), format!("*!*@{host}"));
            assert_eq!(
                crate::command::normalize_ban_mask(&format!("~m:{host}")),
                format!("~m:*!*@{host}")
            );
        }
        assert!(is_too_wide(Kline, &normalize(Kline, "0.0.0.0/0").unwrap()));
        assert_eq!(normalize(Dline, "2001:db8::/32").unwrap(), "2001:db8::/32");
    }

    #[test]
    fn masks_that_hit_everybody_are_recognised() {
        use BanKind::{Dline, Kline};
        for (kind, mask, wide) in [
            (Kline, "*!*@*", true),
            (Kline, "*!*@*.*", true),
            (Kline, "?*!**@?*", true),
            (Kline, "*!*@0.0.0.0/0", true),
            (Kline, "*!*@::/3", true),
            (Kline, "*!*@10.0.0.0/8", false),
            (Kline, "*!*@*.example", false),
            (Kline, "bad!*@0.0.0.0/0", false),
            (Kline, "x*!*@*", false),
            (Dline, "*", true),
            (Dline, "*.*.*.*", true),
            (Dline, "0.0.0.0/1", true),
            (Dline, "10.*", false),
            (Dline, "2001:db8::/32", false),
        ] {
            assert_eq!(is_too_wide(kind, mask), wide, "{mask}");
        }
    }
}
