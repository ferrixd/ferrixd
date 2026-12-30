//! IRCv3 capability negotiation.
//!
//! A capability is a feature the client opts into with `CAP REQ`. We model the
//! supported set as a compact bitset ([`CapSet`]) stored lock-free on each
//! [`crate::state::ClientEntry`] (an `AtomicU32`), so the broadcast hot path can
//! read a recipient's caps without taking a lock.

/// SASL mechanisms advertised in `CAP LS` and accepted by `AUTHENTICATE`.
pub const SASL_MECHANISMS: &[&str] = &["PLAIN", "EXTERNAL", "SCRAM-SHA-256"];

/// The passkey mechanism, appended to the `sasl` value while `[passkeys]`
/// is enabled.
pub const SASL_PASSKEY: &str = "WEBAUTHN";
/// Offered in addition while `[external_auth.oauth]` is configured.
pub const SASL_BEARER: &str = "OAUTHBEARER";

/// The longest password `REGISTER` accepts, in bytes (advertised as the
/// `draft/account-registration` key `max-password-length`). Small enough
/// that `REGISTER <account> <email> <password>` with a typical account name
/// and address fits the default 512-byte line; an upper bound, since the
/// whole line must fit (a very long name and address leave less room).
pub const MAX_PASSWORD_LEN: usize = 256;

/// `draft/multiline` limits, advertised as the capability's value and enforced
/// when a batch is assembled (a client cannot honour a limit it is not told).
pub const MULTILINE_MAX_BYTES: usize = 4096;
/// Maximum lines in one `draft/multiline` batch.
pub const MULTILINE_MAX_LINES: usize = 100;

/// A single capability. The discriminant doubles as the bit index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    Sasl,
    MessageTags,
    ServerTime,
    EchoMessage,
    AccountTag,
    AwayNotify,
    ExtendedJoin,
    ChgHost,
    SetName,
    MultiPrefix,
    UserhostInNames,
    CapNotify,
    InviteNotify,
    Batch,
    ChatHistory,
    StandardReplies,
    /// `draft/metadata-2`, the predecessor of [`Cap::Metadata3`], kept for a
    /// transition. A client that negotiated both gets the new one.
    Metadata2,
    LabeledResponse,
    Multiline,
    AccountRegistration,
    AccountNotify,
    ExtendedMonitor,
    ReadMarker,
    EventPlayback,
    MessageRedaction,
    ChannelRename,
    NoImplicitNames,
    PreAway,
    ExtendedIsupport,
    /// `soju.im/search` — server-side message search (`SEARCH`). Offered only
    /// when the server has a search index (persistence with `search = true`).
    Search,
    /// `ferrix.chat/calls` — voice/video call signalling (`[calls] enabled`).
    Calls,
    /// `ferrix.chat/e2ee` — the E2EE key directory (`[e2ee] enabled`).
    E2ee,
    /// `draft/webpush` (also offered as `soju.im/webpush`) — Web Push
    /// notifications (`[webpush] enabled`).
    WebPush,
    /// `draft/oper-tag` — a `draft/oper` tag on everything an IRC operator
    /// sends.
    OperTag,
    /// `draft/metadata-3` — metadata on users and channels.
    Metadata3,
    /// `draft/bot-cmds` — commands of bots (see [`crate::botcmds`]).
    BotCmds,
    /// `draft/bot-tools` — the steps of bots at work (see [`crate::bottools`]).
    BotTools,
    /// `obby.world/channel-bots` — which bots a channel has (see
    /// [`crate::botlist`]).
    ChannelBots,
    /// Not on the wire: the bots of plugins, which run in this process, learn
    /// the ID of who sent a message ([`crate::deliver::SENDER_TAG`]). It is
    /// not in [`Cap::ALL`], so nobody can ask for it.
    SenderId,
    /// `obsidianirc/cmdslist` — which commands the client can use.
    CmdsList,
    /// `obby.world/whois` — `WHOIS` replies as batches, with the user's
    /// connections.
    WhoisBatch,
    /// `draft/named-modes` — modes with names, and `PROP` to change them.
    NamedModes,
}

impl Cap {
    /// Every capability we support, in advertisement order.
    pub const ALL: &'static [Cap] = &[
        Cap::Sasl,
        Cap::MessageTags,
        Cap::ServerTime,
        Cap::EchoMessage,
        Cap::AccountTag,
        Cap::AwayNotify,
        Cap::ExtendedJoin,
        Cap::ChgHost,
        Cap::SetName,
        Cap::MultiPrefix,
        Cap::UserhostInNames,
        Cap::CapNotify,
        Cap::InviteNotify,
        Cap::Batch,
        Cap::ChatHistory,
        Cap::StandardReplies,
        Cap::Metadata3,
        Cap::Metadata2,
        Cap::LabeledResponse,
        Cap::Multiline,
        Cap::AccountRegistration,
        Cap::AccountNotify,
        Cap::ExtendedMonitor,
        Cap::ReadMarker,
        Cap::EventPlayback,
        Cap::MessageRedaction,
        Cap::ChannelRename,
        Cap::NoImplicitNames,
        Cap::PreAway,
        Cap::ExtendedIsupport,
        Cap::Search,
        Cap::Calls,
        Cap::E2ee,
        Cap::WebPush,
        Cap::OperTag,
        Cap::BotCmds,
        Cap::BotTools,
        Cap::ChannelBots,
        Cap::CmdsList,
        Cap::WhoisBatch,
        Cap::NamedModes,
    ];

    /// This capability's bit in a [`CapSet`].
    #[must_use]
    pub const fn bit(self) -> u64 {
        1 << (self as u64)
    }

    /// The capability's wire name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Cap::Sasl => "sasl",
            Cap::MessageTags => "message-tags",
            Cap::ServerTime => "server-time",
            Cap::EchoMessage => "echo-message",
            Cap::AccountTag => "account-tag",
            Cap::AwayNotify => "away-notify",
            Cap::ExtendedJoin => "extended-join",
            Cap::ChgHost => "chghost",
            Cap::SetName => "setname",
            Cap::MultiPrefix => "multi-prefix",
            Cap::UserhostInNames => "userhost-in-names",
            Cap::CapNotify => "cap-notify",
            Cap::InviteNotify => "invite-notify",
            Cap::Batch => "batch",
            Cap::ChatHistory => "draft/chathistory",
            Cap::StandardReplies => "standard-replies",
            Cap::Metadata2 => "draft/metadata-2",
            Cap::Metadata3 => "draft/metadata-3",
            Cap::LabeledResponse => "labeled-response",
            Cap::Multiline => "draft/multiline",
            Cap::AccountRegistration => "draft/account-registration",
            Cap::AccountNotify => "account-notify",
            Cap::ExtendedMonitor => "extended-monitor",
            Cap::ReadMarker => "draft/read-marker",
            Cap::EventPlayback => "draft/event-playback",
            Cap::MessageRedaction => "draft/message-redaction",
            Cap::ChannelRename => "draft/channel-rename",
            Cap::NoImplicitNames => "no-implicit-names",
            Cap::PreAway => "draft/pre-away",
            Cap::ExtendedIsupport => "draft/extended-isupport",
            Cap::Search => "soju.im/search",
            Cap::Calls => "ferrix.chat/calls",
            Cap::E2ee => "ferrix.chat/e2ee",
            Cap::WebPush => "draft/webpush",
            Cap::OperTag => "draft/oper-tag",
            Cap::BotCmds => "draft/bot-cmds",
            Cap::BotTools => "draft/bot-tools",
            Cap::ChannelBots => "obby.world/channel-bots",
            Cap::SenderId => "",
            Cap::CmdsList => "obsidianirc/cmdslist",
            Cap::WhoisBatch => "obby.world/whois",
            Cap::NamedModes => "draft/named-modes",
        }
    }

    /// Resolve a wire name (or a ratified alias) to a capability.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Cap> {
        resolve(name, RATIFIED)
    }

    /// The ratified name advertised alongside this draft capability during
    /// its alias window, if any (see [`RATIFIED`]).
    #[must_use]
    pub fn ratified_alias(self) -> Option<&'static str> {
        alias_of(self, RATIFIED)
    }

    /// The `CAP LS` advertisement token, e.g. `server-time` or
    /// `sasl=PLAIN,EXTERNAL`.
    #[must_use]
    pub fn ls_token(self) -> String {
        match self {
            Cap::Sasl => format!("sasl={}", SASL_MECHANISMS.join(",")),
            Cap::Multiline => {
                format!(
                    "draft/multiline=max-bytes={MULTILINE_MAX_BYTES},max-lines={MULTILINE_MAX_LINES}"
                )
            }
            // The registration policy a client must satisfy (IRCv3
            // draft/account-registration): no e-mail, and any account name.
            Cap::AccountRegistration => {
                format!(
                    "draft/account-registration=before-connect,custom-account-name,max-password-length={MAX_PASSWORD_LEN}"
                )
            }
            // The limits a client must respect (draft/metadata). Only
            // `max-subs`: `max-keys` and `max-value-bytes` would be global
            // limits, but profile keys (`display-name`, `bio`, …) have their
            // own (outside the key count, and in characters, not bytes).
            // `max-key-bytes` is left out with them: a longer key is
            // answered with `INVALID_KEY`.
            Cap::Metadata2 | Cap::Metadata3 => {
                let before = if matches!(self, Cap::Metadata3) {
                    "before-connect,"
                } else {
                    ""
                };
                format!(
                    "{}={before}max-subs={}",
                    self.name(),
                    crate::command::MAX_METADATA_SUBS
                )
            }
            // The signalling protocol version (features: `CALL INFO`).
            Cap::Calls => format!(
                "ferrix.chat/calls=version={}",
                crate::calls::PROTOCOL_VERSION
            ),
            other => other.name().to_owned(),
        }
    }
}

/// A set of capabilities, one bit each.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CapSet(u64);

impl CapSet {
    /// The empty set.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Reconstruct from raw bits (as stored in the atomic).
    #[must_use]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// The raw bits (for storing in the atomic).
    #[must_use]
    pub const fn bits(self) -> u64 {
        self.0
    }

    /// Does the set contain `cap`?
    #[must_use]
    pub const fn has(self, cap: Cap) -> bool {
        self.0 & cap.bit() != 0
    }

    /// Can a client with this set take what `cap` gates? Like [`Self::has`],
    /// but `draft/multiline` framing also needs `batch`: a client that
    /// negotiated only the former cannot read a `BATCH` line, so it is
    /// treated as one without either and gets the lines one by one. A batch of
    /// one of the capabilities for bots consists of tags, so it needs
    /// `message-tags` as well.
    #[must_use]
    pub const fn admits(self, cap: Cap) -> bool {
        self.has(cap)
            && match cap {
                Cap::Multiline => self.has(Cap::Batch),
                Cap::BotCmds | Cap::BotTools | Cap::ChannelBots => {
                    self.has(Cap::Batch) && self.has(Cap::MessageTags)
                }
                _ => true,
            }
    }

    /// Does this client get metadata, in either version's format?
    #[must_use]
    pub const fn metadata(self) -> bool {
        self.has(Cap::Metadata2) || self.has(Cap::Metadata3)
    }

    /// Is this a *metadata-aware client* of `draft/metadata-3`, which
    /// synchronizes metadata by itself? That needs `batch` too.
    #[must_use]
    pub const fn metadata_sync(self) -> bool {
        self.has(Cap::Metadata3) && self.has(Cap::Batch)
    }

    /// Add a capability.
    pub fn insert(&mut self, cap: Cap) {
        self.0 |= cap.bit();
    }

    /// Remove a capability.
    pub fn remove(&mut self, cap: Cap) {
        self.0 &= !cap.bit();
    }

    /// Keep only the bits in `mask`.
    #[must_use]
    pub const fn masked(self, mask: u64) -> Self {
        Self(self.0 & mask)
    }
}

/// Draft capabilities whose specification has been ratified upstream:
/// `(capability, ratified name)`. During the alias window the server
/// advertises **both** names (`CAP LS`), accepts either in `CAP REQ`, and
/// lists both in `CAP LIST`; the `draft/` name is dropped in a later minor
/// release, announced in the changelog. Tracked by `ci/ircv3-drafts.toml`.
pub const RATIFIED: &[(Cap, &str)] = &[];

/// Vendor names of capabilities that implement the same specification and
/// are offered alongside it, so clients written against either name work:
/// `soju.im/webpush` is the name soju, gamja and Goguma use for what the
/// IRCv3 draft calls `draft/webpush`. Listed, requested and dropped
/// exactly like a ratified alias.
pub const VENDOR_ALIASES: &[(Cap, &str)] = &[(Cap::WebPush, "soju.im/webpush")];

fn resolve(name: &str, ratified: &[(Cap, &str)]) -> Option<Cap> {
    Cap::ALL
        .iter()
        .copied()
        .find(|c| c.name() == name)
        .or_else(|| ratified.iter().find(|(_, n)| *n == name).map(|(c, _)| *c))
        .or_else(|| {
            VENDOR_ALIASES
                .iter()
                .find(|(_, n)| *n == name)
                .map(|(c, _)| *c)
        })
}

fn alias_of(cap: Cap, ratified: &[(Cap, &'static str)]) -> Option<&'static str> {
    ratified
        .iter()
        .chain(VENDOR_ALIASES)
        .find(|(c, _)| *c == cap)
        .map(|(_, n)| *n)
}

/// The `CAP LS` tokens of `cap`: its own, plus its ratified alias (with the
/// same value) during the alias window.
fn ls_tokens(cap: Cap, token: String, ratified: &[(Cap, &'static str)]) -> Vec<String> {
    match alias_of(cap, ratified) {
        Some(alias) => {
            let value = token.strip_prefix(cap.name()).unwrap_or("").to_owned();
            vec![token, format!("{alias}{value}")]
        }
        None => vec![token],
    }
}

/// What the operator demands of a new account, as the value of
/// `draft/account-registration` says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegistrationPolicy {
    /// An e-mail address must be given (and proven).
    pub email_required: bool,
    /// Fewest characters a password may have.
    pub min_password_length: usize,
}

impl RegistrationPolicy {
    fn describe(self, token: &mut String) {
        token.push_str(&format!(
            ",min-password-length={}",
            self.min_password_length
        ));
        if self.email_required {
            token.push_str(",email-required");
        }
    }
}

/// `CAP NEW` / `CAP DEL` lines for a change in which capabilities are
/// offered: `(new tokens, removed names)`, each space-separated, `None`
/// when empty.
#[must_use]
pub fn availability_change(
    before: &[Cap],
    after: &[Cap],
    policy: RegistrationPolicy,
) -> (Option<String>, Option<String>) {
    let added: Vec<String> = after
        .iter()
        .filter(|c| !before.contains(c))
        .flat_map(|c| {
            let mut token = c.ls_token();
            if *c == Cap::AccountRegistration {
                policy.describe(&mut token);
            }
            ls_tokens(*c, token, RATIFIED)
        })
        .collect();
    let removed: Vec<&str> = before
        .iter()
        .filter(|c| !after.contains(c))
        .flat_map(|c| std::iter::once(c.name()).chain(c.ratified_alias()))
        .collect();
    (
        (!added.is_empty()).then(|| added.join(" ")),
        (!removed.is_empty()).then(|| removed.join(" ")),
    )
}

/// The full `CAP LS` capability list. `sts` (strict transport security) is a
/// per-connection advertisement — its value differs between plaintext and TLS
/// connections and it is deliberately NOT a [`Cap`] (clients must not `REQ`
/// it) — so the caller passes the ready-made token, if any.
#[must_use]
pub fn ls_line(
    sts_token: Option<&str>,
    policy: RegistrationPolicy,
    available: impl Fn(Cap) -> bool,
) -> String {
    let mut tokens: Vec<String> = Cap::ALL
        .iter()
        .filter(|c| available(**c))
        .map(|c| {
            let mut token = c.ls_token();
            if *c == Cap::AccountRegistration {
                policy.describe(&mut token);
            }
            token
        })
        .zip(Cap::ALL.iter().filter(|c| available(**c)))
        .flat_map(|(token, c)| ls_tokens(*c, token, RATIFIED))
        .collect();
    if let Some(sts) = sts_token {
        tokens.push(sts.to_owned());
    }
    tokens.join(" ")
}

/// The names of currently-enabled caps, space-separated (for `CAP LIST`).
#[must_use]
pub fn list_line(caps: CapSet) -> String {
    Cap::ALL
        .iter()
        .copied()
        .filter(|c| caps.has(*c))
        .flat_map(|c| std::iter::once(c.name()).chain(c.ratified_alias()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Outcome of parsing a `CAP REQ` argument.
#[derive(Debug, PartialEq, Eq)]
pub enum ReqParse {
    /// All tokens are known; apply these `(cap, enable)` changes atomically.
    Ok(Vec<(Cap, bool)>),
    /// At least one token was unknown; the whole request must be NAKed.
    Unknown,
}

/// Parse a `CAP REQ` token list (space-separated, each optionally `-`-prefixed
/// to disable). Any unknown token invalidates the whole request.
#[must_use]
pub fn parse_req(arg: &str) -> ReqParse {
    let mut changes = Vec::new();
    for token in arg.split_whitespace() {
        let (enable, name) = match token.strip_prefix('-') {
            Some(rest) => (false, rest),
            None => (true, token),
        };
        match Cap::from_name(name) {
            Some(cap) => changes.push((cap, enable)),
            None => return ReqParse::Unknown,
        }
    }
    ReqParse::Ok(changes)
}

/// The IRC line limit, CRLF included.
pub const MAX_LINE: usize = 512;

/// Split a `CAP LS` token list into lines of at most `budget` bytes
/// (CAP 302 continuation replies). A token longer than the budget gets a
/// line of its own.
#[must_use]
pub fn split_ls(list: &str, budget: usize) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for token in list.split(' ').filter(|t| !t.is_empty()) {
        if !current.is_empty() && current.len() + 1 + token.len() > budget {
            lines.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(token);
    }
    lines.push(current);
    lines
}

/// Group tokens into lines of at most `max_count` tokens and `budget`
/// bytes (each token is preceded by a space).
#[must_use]
pub fn group_tokens(tokens: &[String], max_count: usize, budget: usize) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut current: Vec<String> = Vec::new();
    let mut used = 0;
    for token in tokens {
        if !current.is_empty() && (current.len() >= max_count || used + 1 + token.len() > budget) {
            groups.push(std::mem::take(&mut current));
            used = 0;
        }
        used += 1 + token.len();
        current.push(token.clone());
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}

/// Fit a `CAP LS` token list into one line of at most `budget` bytes for a
/// client without CAP 302: vendor aliases go first, then trailing tokens.
#[must_use]
pub fn fit_ls(list: &str, budget: usize) -> String {
    let aliases: Vec<&str> = VENDOR_ALIASES.iter().map(|(_, name)| *name).collect();
    let mut tokens: Vec<&str> = list.split(' ').filter(|t| !t.is_empty()).collect();
    let len = |tokens: &[&str]| {
        tokens
            .iter()
            .map(|t| t.len() + 1)
            .sum::<usize>()
            .saturating_sub(1)
    };
    if len(&tokens) > budget {
        tokens.retain(|t| !aliases.contains(&t.split('=').next().unwrap_or(t)));
    }
    while len(&tokens) > budget && tokens.pop().is_some() {}
    tokens.join(" ")
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn policy(email_required: bool) -> RegistrationPolicy {
        RegistrationPolicy {
            email_required,
            min_password_length: 8,
        }
    }

    #[test]
    fn bits_are_unique() {
        let mut seen = 0u64;
        for cap in Cap::ALL {
            assert_eq!(seen & cap.bit(), 0, "duplicate bit for {}", cap.name());
            seen |= cap.bit();
        }
    }

    #[test]
    fn set_insert_remove_has() {
        let mut caps = CapSet::empty();
        assert!(!caps.has(Cap::ServerTime));
        caps.insert(Cap::ServerTime);
        assert!(caps.has(Cap::ServerTime));
        caps.remove(Cap::ServerTime);
        assert!(!caps.has(Cap::ServerTime));
    }

    #[test]
    fn ls_line_includes_sasl_mechanisms() {
        let line = ls_line(None, policy(false), |_| true);
        assert!(line.contains("sasl=PLAIN,EXTERNAL"));
        assert!(line.contains("server-time"));
        assert!(line.contains("echo-message"));
        assert!(!line.contains("sts="));
    }

    #[test]
    fn ls_line_flags_email_required_when_verifying() {
        assert!(!ls_line(None, policy(false), |_| true).contains("email-required"));
        assert!(ls_line(None, policy(true), |_| true).contains(
            "draft/account-registration=before-connect,custom-account-name,max-password-length=256,min-password-length=8,email-required"
        ));
    }

    #[test]
    fn ls_line_appends_sts_token() {
        let line = ls_line(Some("sts=port=6697"), policy(false), |_| true);
        assert!(line.ends_with("sts=port=6697"));
        // sts must not be REQable.
        assert_eq!(parse_req("sts"), ReqParse::Unknown);
    }

    #[test]
    fn ratified_aliases_resolve_and_advertise_both_names() {
        let table: &[(Cap, &str)] = &[(Cap::Multiline, "multiline")];
        assert_eq!(resolve("multiline", table), Some(Cap::Multiline));
        assert_eq!(resolve("draft/multiline", table), Some(Cap::Multiline));
        assert_eq!(resolve("multiline", &[]), None);
        let tokens = ls_tokens(Cap::Multiline, Cap::Multiline.ls_token(), table);
        assert_eq!(tokens.len(), 2);
        assert!(tokens[1].starts_with("multiline=max-bytes="), "{tokens:?}");
        assert_eq!(ls_tokens(Cap::Batch, "batch".into(), table), ["batch"]);
    }

    #[test]
    fn availability_changes_become_new_and_del() {
        let (new, del) = availability_change(
            &[Cap::Batch, Cap::Calls],
            &[Cap::Batch, Cap::E2ee],
            policy(false),
        );
        assert_eq!(new.as_deref(), Some("ferrix.chat/e2ee"));
        assert_eq!(del.as_deref(), Some("ferrix.chat/calls"));
        assert_eq!(
            availability_change(&[Cap::Batch], &[Cap::Batch], policy(false)),
            (None, None)
        );
    }

    #[test]
    fn webpush_is_offered_under_both_names() {
        assert_eq!(Cap::from_name("draft/webpush"), Some(Cap::WebPush));
        assert_eq!(Cap::from_name("soju.im/webpush"), Some(Cap::WebPush));
        assert_eq!(Cap::WebPush.ratified_alias(), Some("soju.im/webpush"));
        let (new, del) = availability_change(&[], &[Cap::WebPush], policy(false));
        assert_eq!(new.as_deref(), Some("draft/webpush soju.im/webpush"));
        assert_eq!(del, None);
        let (_, del) = availability_change(&[Cap::WebPush], &[], policy(false));
        assert_eq!(del.as_deref(), Some("draft/webpush soju.im/webpush"));
    }

    #[test]
    fn every_draft_capability_is_tracked() {
        let tracked = include_str!("../../../ci/ircv3-drafts.toml");
        for cap in Cap::ALL {
            if cap.name().starts_with("draft/") {
                assert!(
                    tracked.contains(&format!("name = \"{}\"", cap.name())),
                    "{} is missing from ci/ircv3-drafts.toml",
                    cap.name()
                );
            }
        }
    }

    /// The rows of the capability matrix in `docs/reference/capabilities.md`:
    /// `(capability, spec status, specification cell)`.
    #[allow(clippy::expect_used)]
    fn documented_matrix(doc: &str) -> Vec<(String, String, String)> {
        let start = doc
            .find("## Capability matrix")
            .expect("capabilities.md has a capability matrix section");
        let section = &doc[start..];
        let end = section[2..].find("\n## ").map_or(section.len(), |i| i + 2);
        let mut lines = section[..end].lines();
        lines
            .find(|line| line.starts_with("| Capability | Spec status"))
            .expect("the capability matrix has its header row");
        lines
            .skip(1) // the |---| separator row
            .take_while(|line| line.starts_with('|'))
            .map(|line| {
                let cells: Vec<&str> = line.trim_matches('|').split(" | ").collect();
                assert!(
                    cells.len() == 5 && cells[0].trim().starts_with('`'),
                    "malformed capability matrix row (expected 5 cells, a `name` first): {line}"
                );
                (
                    cells[0].trim().trim_matches('`').to_owned(),
                    cells[1].trim().to_owned(),
                    cells[2].trim().to_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn capability_matrix_matches_the_implementation() {
        let doc = include_str!("../../../docs/reference/capabilities.md");
        let readme = include_str!("../../../README.md");
        let matrix = documented_matrix(doc);

        let implemented: std::collections::BTreeSet<&str> =
            Cap::ALL.iter().map(|cap| cap.name()).collect();
        let documented: std::collections::BTreeSet<&str> = matrix
            .iter()
            .map(|(name, _, _)| name.as_str())
            .filter(|name| *name != "sts")
            .collect();
        let missing: Vec<_> = implemented.difference(&documented).collect();
        let unknown: Vec<_> = documented.difference(&implemented).collect();
        assert!(
            missing.is_empty(),
            "capabilities missing from the matrix in docs/reference/capabilities.md: {missing:?}"
        );
        assert!(
            unknown.is_empty(),
            "the matrix documents capabilities the server does not implement: {unknown:?}"
        );
        let mut rows_per_name: std::collections::BTreeMap<&str, usize> =
            std::collections::BTreeMap::new();
        for (name, _, _) in &matrix {
            *rows_per_name.entry(name.as_str()).or_default() += 1;
        }
        let duplicates: Vec<_> = rows_per_name.iter().filter(|(_, n)| **n > 1).collect();
        assert!(
            duplicates.is_empty(),
            "the matrix lists a capability more than once: {duplicates:?}"
        );
        assert_eq!(
            rows_per_name.get("sts"),
            Some(&1),
            "the matrix needs exactly one `sts` row"
        );

        // Names with the prefix that are not from IRCv3 have to say so.
        let tracked = include_str!("../../../ci/ircv3-drafts.toml");
        let from_elsewhere = |name: &str| {
            tracked
                .split("[[spec]]")
                .any(|s| s.contains(&format!("name = \"{name}\"\n")) && s.contains("\nrepo = "))
        };
        for (name, status, spec) in &matrix {
            let expected: &[&str] = if from_elsewhere(name) {
                &["vendor"]
            } else if name.starts_with("draft/") {
                &["draft", "proposed"]
            } else if name.contains('/') {
                &["vendor"]
            } else {
                &["stable"]
            };
            assert!(
                expected.contains(&status.as_str()),
                "{name} is documented as `{status}`, expected one of {expected:?}"
            );
            assert!(
                spec.contains("](") && spec.ends_with(')'),
                "{name} has no specification link: {spec}"
            );
        }

        let count = Cap::ALL.len();
        for (file, text, phrase) in [
            (
                "docs/reference/capabilities.md",
                doc,
                format!("**{count} negotiable capabilities**"),
            ),
            (
                "docs/reference/capabilities.md",
                doc,
                format!("Counted as **{count}**"),
            ),
            ("README.md", readme, format!("IRCv3-{count}_capabilities")),
            (
                "README.md",
                readme,
                format!("{count} negotiable capabilities"),
            ),
            (
                "docs/index.md",
                include_str!("../../../docs/index.md"),
                format!("{count} negotiable capabilities"),
            ),
            (
                "docs/guide/what-is-ferrixd.md",
                include_str!("../../../docs/guide/what-is-ferrixd.md"),
                format!("{count} negotiable capabilities"),
            ),
            (
                "docs/.vitepress/theme/components/FxStats.vue",
                include_str!("../../../docs/.vitepress/theme/components/FxStats.vue"),
                format!("value: {count},"),
            ),
        ] {
            assert!(
                text.contains(&phrase),
                "{file} should say `{phrase}` (the server implements {count} capabilities)"
            );
        }
    }

    #[test]
    fn parse_req_known_and_unknown() {
        assert_eq!(
            parse_req("server-time -echo-message"),
            ReqParse::Ok(vec![(Cap::ServerTime, true), (Cap::EchoMessage, false)])
        );
        assert_eq!(parse_req("server-time bogus"), ReqParse::Unknown);
    }

    #[test]
    fn long_ls_lists_are_split_or_fitted() {
        let list = (0..60)
            .map(|i| format!("vendor.example/cap-{i:02}"))
            .collect::<Vec<_>>()
            .join(" ");
        let lines = split_ls(&list, 100);
        assert!(lines.len() > 1);
        assert!(lines.iter().all(|l| l.len() <= 100));
        assert_eq!(lines.join(" "), list);
        let fitted = fit_ls(&format!("sasl soju.im/webpush {list}"), 100);
        assert!(fitted.len() <= 100);
        assert!(fitted.starts_with("sasl vendor.example/cap-00"), "{fitted}");
        assert_eq!(fit_ls("a b", 100), "a b");
    }

    #[test]
    fn isupport_tokens_respect_count_and_bytes() {
        let tokens: Vec<String> = (0..30)
            .map(|i| format!("TOKEN{i}={}", "x".repeat(40)))
            .collect();
        let groups = group_tokens(&tokens, 13, 300);
        assert!(groups.iter().all(|g| g.len() <= 13));
        assert!(
            groups
                .iter()
                .all(|g| g.iter().map(|t| t.len() + 1).sum::<usize>() <= 300)
        );
        assert_eq!(groups.concat(), tokens);
    }
}
