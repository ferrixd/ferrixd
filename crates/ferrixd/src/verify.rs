//! Self-registration policy (`[account_registration]`): e-mail verification
//! codes for `REGISTER`/`VERIFY` (IRCv3 `draft/account-registration`) and the
//! per-IP registration rate limit.
//!
//! A code is random (OS CSPRNG), shown to the user exactly once — in the mail
//! or handed to the delivery command — and stored only as its SHA-256, so a
//! database or S2S leak does not reveal pending codes. Comparison is
//! constant-time.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use dashmap::DashMap;
use parking_lot::RwLock;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::config::{RegistrationConfig, VerificationMode};

/// Code alphabet: upper-case letters and digits without the look-alikes
/// `0`/`O`, `1`/`I`/`L` — codes are typed by hand.
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// The `ISUPPORT` token of a server that nobody can connect to without an
/// account (draft/account-registration).
pub const ACCOUNT_REQUIRED_TOKEN: &str = "draft/ACCOUNTREQUIRED";

/// How `ISUPPORT` says that an account is now `required`, or no longer.
pub(crate) fn account_required_change(required: bool) -> &'static str {
    if required {
        ACCOUNT_REQUIRED_TOKEN
    } else {
        "-draft/ACCOUNTREQUIRED"
    }
}

/// Most source networks whose registrations are tracked at once.
const MAX_SOURCES: usize = 100_000;

/// The live registration policy plus its rate-limit state.
#[derive(Debug, Default)]
pub struct Registration {
    config: RwLock<RegistrationConfig>,
    /// Recent registrations per source network (the IPv4 address or the
    /// IPv6 /64, see [`crate::authlimit::source_key`]): their time (epoch
    /// secs) and the [`Reservation`] that counted them.
    recent: DashMap<IpAddr, VecDeque<(u64, u64)>>,
    /// Numbers [`Reservation`]s.
    next_reservation: std::sync::atomic::AtomicU64,
    /// When a full table was last swept on demand (epoch secs), so refused
    /// sources cannot make every request scan the whole table.
    last_full_purge: std::sync::atomic::AtomicU64,
    /// Held while a new source is checked against [`MAX_SOURCES`] and
    /// added, so parallel new sources cannot overrun the table.
    admission: parking_lot::Mutex<()>,
    /// Outstanding password reset codes.
    pub resets: Resets,
}

impl Registration {
    /// Replace the policy (config apply / REHASH).
    pub fn set_config(&self, config: RegistrationConfig) {
        *self.config.write() = config;
    }

    /// The current policy.
    #[must_use]
    pub fn config(&self) -> RegistrationConfig {
        self.config.read().clone()
    }

    /// Whether a client must log in to connect (`required`).
    #[must_use]
    pub fn account_required(&self) -> bool {
        self.config.read().required
    }

    /// Decide something by whether an account is required, which does not
    /// change until `decide` is done.
    pub fn with_required<T>(&self, decide: impl FnOnce(bool) -> T) -> T {
        let config = self.config.read();
        decide(config.required)
    }

    /// Whether whoever has no account can get as far as registering one:
    /// not when connecting takes an account and registering a connection.
    #[must_use]
    pub fn reachable(&self) -> bool {
        let config = self.config.read();
        !config.required || config.before_connect
    }

    /// Whether new accounts must verify an e-mail address.
    #[must_use]
    pub fn email_required(&self) -> bool {
        self.config.read().verification != VerificationMode::None
    }

    /// What a client must know to register (the capability's value).
    #[must_use]
    pub fn cap_policy(&self) -> crate::cap::RegistrationPolicy {
        crate::cap::RegistrationPolicy {
            email_required: self.email_required(),
            min_password_length: self.config.read().min_password_length,
        }
    }

    /// Whether a forgotten password can be reset by e-mail.
    #[must_use]
    pub fn reset_offered(&self) -> bool {
        self.email_required() && self.config.read().password_reset
    }

    /// Count a registration attempt from `ip`; `false` when it exceeds the
    /// hourly limit (the attempt is then not counted).
    ///
    /// The limit is per source network, like the login throttle: one IPv6
    /// /64 is a single subscriber, and counting its addresses one by one
    /// would let it register without limit (and grow this table without
    /// bound within the hour).
    pub fn allow(&self, ip: IpAddr) -> bool {
        self.reserve(ip).is_ok()
    }

    /// [`Self::allow`], returning the place it counted, for
    /// [`Self::refund`], or why it was refused.
    ///
    /// # Errors
    ///
    /// [`Refusal::Quota`] when the source used its hourly allowance,
    /// [`Refusal::Busy`] when the server tracks as many sources as it can.
    pub fn reserve(&self, ip: IpAddr) -> Result<Reservation, Refusal> {
        let limit = self.config.read().max_per_ip_per_hour;
        if limit == 0 {
            return Ok(Reservation(0));
        }
        let now = crate::state::now_unix();
        let key = crate::authlimit::source_key(ip);
        if self.recent.len() >= MAX_SOURCES && !self.recent.contains_key(&key) {
            // Sweep at most once a minute here (housekeeping does it too);
            // until then a full table refuses new sources (below).
            let last = self
                .last_full_purge
                .load(std::sync::atomic::Ordering::Relaxed);
            if now.saturating_sub(last) >= 60
                && self
                    .last_full_purge
                    .compare_exchange(
                        last,
                        now,
                        std::sync::atomic::Ordering::Relaxed,
                        std::sync::atomic::Ordering::Relaxed,
                    )
                    .is_ok()
            {
                self.purge();
            }
            // The admission below decides (under its lock): a source that
            // another request added meanwhile is still admitted.
        }
        // A new source is checked and added in one step (a known one takes
        // the indexed path below).
        // (A known source is updated in place, never re-inserted: a refund
        // may remove it meanwhile, and a re-insert outside the admission
        // lock could then pass the cap.)
        let _admission;
        let mut recent = match self.recent.get_mut(&key) {
            Some(known) => known,
            None => {
                let guard = self.admission.lock();
                if self.recent.len() >= MAX_SOURCES && !self.recent.contains_key(&key) {
                    return Err(Refusal::Busy);
                }
                _admission = guard;
                self.recent.entry(key).or_default()
            }
        };
        // By time, not position: two addresses of one /64 may append out
        // of order.
        recent.retain(|&(t, _)| now.saturating_sub(t) < 3600);
        if recent.len() >= limit as usize {
            return Err(Refusal::Quota);
        }
        let id = self
            .next_reservation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        recent.push_back((now, id));
        Ok(Reservation(id))
    }

    /// Give back the registration `reservation` counted for `ip` (the
    /// server was too busy to try it): that one, not a later request's.
    pub fn refund(&self, ip: IpAddr, reservation: Reservation) {
        let key = crate::authlimit::source_key(ip);
        if let Some(mut recent) = self.recent.get_mut(&key) {
            recent.retain(|&(_, id)| id != reservation.0);
        }
        // Its last reservation gone, the source frees its place in the
        // table (checked again under the map's lock: a reservation made
        // meanwhile keeps it).
        self.recent.remove_if(&key, |_, recent| recent.is_empty());
    }

    /// Forget rate-limit windows that have fully elapsed (housekeeping).
    pub fn purge(&self) {
        let now = crate::state::now_unix();
        self.recent.retain(|_, times| {
            times.retain(|&(t, _)| now.saturating_sub(t) < 3600);
            !times.is_empty()
        });
        self.resets.purge();
    }
}

/// Password reset codes, on the server they were asked for. In memory only:
/// a restart ends them, and the user asks again.
#[derive(Debug, Default)]
pub struct Resets {
    state: parking_lot::Mutex<ResetState>,
}

#[derive(Debug, Default)]
struct ResetState {
    /// The code of each account (folded): one at a time, the latest.
    codes: HashMap<String, ResetCode>,
    /// When codes were asked for from a source network, and sent to an
    /// account (epoch ms, the last hour).
    sources: HashMap<IpAddr, Vec<u64>>,
    sent: HashMap<String, Vec<u64>>,
}

#[derive(Debug)]
struct ResetCode {
    hash: String,
    /// The registration it is for: not a later one of the same name.
    key: crate::account::AccountKey,
    expires_ms: u64,
    /// Wrong codes given meanwhile, by source network.
    failures: HashMap<IpAddr, u32>,
}

impl Resets {
    /// How long a code is good for.
    pub const TTL_MS: u64 = 3_600_000;
    /// Codes one source network may ask for within an hour.
    const PER_SOURCE: usize = 5;
    /// Codes sent to one account within an hour.
    const PER_ACCOUNT: usize = 3;
    /// Wrong codes after which the right one is void for their source: not
    /// for everybody, or anybody could keep the owner from using it.
    const MAX_FAILURES: u32 = 5;
    /// Wrong codes of all sources after which it is void for good.
    const MAX_FAILURES_TOTAL: u32 = 100;

    /// Count a request from `ip`.
    ///
    /// # Errors
    ///
    /// The source asked too often, or the server tracks as many as it can.
    pub fn ask(&self, ip: IpAddr) -> Result<(), Refusal> {
        let now = crate::state::now_millis();
        let mut state = self.state.lock();
        let key = crate::authlimit::source_key(ip);
        if state.sources.len() >= MAX_SOURCES && !state.sources.contains_key(&key) {
            return Err(Refusal::Busy);
        }
        if within_hour(state.sources.entry(key).or_default(), now, Self::PER_SOURCE) {
            Ok(())
        } else {
            Err(Refusal::Quota)
        }
    }

    /// Make `code` the reset code of `account` (folded), registered at
    /// `key`. `false` if it was sent too many already.
    pub fn issue(&self, account: &str, key: crate::account::AccountKey, code: &str) -> bool {
        let now = crate::state::now_millis();
        let mut state = self.state.lock();
        let sent = state.sent.entry(account.to_owned()).or_default();
        if !within_hour(sent, now, Self::PER_ACCOUNT) {
            return false;
        }
        state.codes.insert(
            account.to_owned(),
            ResetCode {
                hash: hash_code(code),
                key,
                expires_ms: now + Self::TTL_MS,
                failures: HashMap::new(),
            },
        );
        true
    }

    /// Whether `code`, given from `ip`, is the one of `account`: the
    /// registration it is for.
    pub fn check(
        &self,
        account: &str,
        code: &str,
        ip: IpAddr,
    ) -> Option<crate::account::AccountKey> {
        let mut state = self.state.lock();
        let issued = state.codes.get_mut(account)?;
        let key = crate::authlimit::source_key(ip);
        if issued.failures.get(&key).copied().unwrap_or(0) >= Self::MAX_FAILURES {
            return None;
        }
        if issued.expires_ms > crate::state::now_millis() && code_matches(code, &issued.hash) {
            return Some(issued.key);
        }
        *issued.failures.entry(key).or_default() += 1;
        if issued.failures.values().sum::<u32>() >= Self::MAX_FAILURES_TOTAL {
            state.codes.remove(account);
        }
        None
    }

    /// The code of `account` was used.
    pub fn spend(&self, account: &str) {
        self.state.lock().codes.remove(account);
    }

    fn purge(&self) {
        let now = crate::state::now_millis();
        let mut state = self.state.lock();
        state.codes.retain(|_, c| c.expires_ms > now);
        let recent = |times: &mut Vec<u64>| {
            times.retain(|&t| now.saturating_sub(t) < 3_600_000);
            !times.is_empty()
        };
        state.sources.retain(|_, times| recent(times));
        state.sent.retain(|_, times| recent(times));
    }
}

/// Count something at `now` unless it happened `limit` times within the
/// last hour.
fn within_hour(times: &mut Vec<u64>, now: u64, limit: usize) -> bool {
    times.retain(|&t| now.saturating_sub(t) < 3_600_000);
    if times.len() >= limit {
        return false;
    }
    times.push(now);
    true
}

/// Why [`Registration::reserve`] refused a registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The source used its hourly allowance.
    Quota,
    /// The server tracks as many sources as it can (none expired yet).
    Busy,
}

/// A registration [`Registration::reserve`] counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reservation(u64);

/// A fresh verification code of `len` characters.
///
/// # Errors
///
/// Returns an error if the OS CSPRNG is unavailable.
pub fn new_code(len: usize) -> Result<String> {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|e| anyhow::anyhow!("gathering entropy: {e}"))?;
    Ok(bytes
        .iter()
        .map(|b| char::from(CODE_ALPHABET[usize::from(*b) % CODE_ALPHABET.len()]))
        .collect())
}

/// The stored form of a code: SHA-256, hex. Codes are compared case-
/// insensitively (users retype them).
#[must_use]
pub fn hash_code(code: &str) -> String {
    let digest = Sha256::digest(code.trim().to_ascii_uppercase().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Whether `code` matches `stored` (a [`hash_code`] value), in constant time.
#[must_use]
pub fn code_matches(code: &str, stored: &str) -> bool {
    hash_code(code).as_bytes().ct_eq(stored.as_bytes()).into()
}

/// A conservative syntax check for an e-mail address: one `@`, a dotted
/// domain, no spaces, control characters or angle brackets (it travels in an
/// SMTP envelope).
#[must_use]
pub fn plausible_email(addr: &str) -> bool {
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && local.len() <= 64
        && domain.len() <= 253
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !domain.contains('@')
        && addr
            .chars()
            .all(|c| !c.is_control() && !c.is_whitespace() && !matches!(c, '<' | '>' | ',' | ';'))
}

/// Percent-encode a value for a URL query component.
fn url_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// What a code is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Prove an e-mail address (`VERIFY`).
    Verify,
    /// Set a new password (`ACCOUNT RESET`).
    Reset,
}

/// What a delivery needs to say.
#[derive(Debug, Clone)]
pub struct CodeMessage {
    /// Network name.
    pub network: String,
    /// The name of this server.
    pub server: String,
    /// What the code is for.
    pub purpose: Purpose,
    /// Account name.
    pub account: String,
    /// Destination address.
    pub email: String,
    /// The plaintext code.
    pub code: String,
}

impl CodeMessage {
    fn verify_url(&self, template: Option<&str>) -> Option<String> {
        template.map(|t| {
            t.replace("{account}", &url_encode(&self.account))
                .replace("{code}", &url_encode(&self.code))
                .replace("{network}", &url_encode(&self.network))
        })
    }
}

/// Hand a verification code to the configured delivery mechanism.
///
/// # Errors
///
/// Returns an error if delivery fails (SMTP error, command failure, timeout)
/// or verification is disabled.
pub async fn deliver(config: &RegistrationConfig, message: &CodeMessage) -> Result<()> {
    let url = message
        .verify_url(config.verify_url.as_deref())
        .filter(|_| message.purpose == Purpose::Verify);
    match config.verification {
        VerificationMode::None => bail!("e-mail verification is disabled"),
        VerificationMode::Smtp => {
            let smtp = config
                .smtp
                .as_ref()
                .context("no [account_registration.smtp]")?;
            let CodeMessage {
                account,
                network,
                code,
                ..
            } = message;
            let (subject, body) = match message.purpose {
                Purpose::Verify => {
                    let mut body = format!(
                        "Hello {account},\n\nyour verification code for {network} is:\n\n    {code}\n\n\
                         Send it from your IRC client with:\n\n    /VERIFY {account} {code}\n"
                    );
                    if let Some(url) = &url {
                        body.push_str(&format!("\nor open: {url}\n"));
                    }
                    body.push_str(&format!(
                        "\nThe code expires in {} hours. If you did not register, ignore this mail.\n",
                        config.code_ttl_secs.div_ceil(3600)
                    ));
                    (&config.subject, body)
                }
                Purpose::Reset => (
                    &config.reset_subject,
                    format!(
                        "Hello {account},\n\nyour code to set a new password for {network} is:\n\n    {code}\n\n\
                         Enter it in the web client, or send it from your IRC client:\n\n    \
                         /ACCOUNT RESET {account} {code} <new password>\n\n\
                         Setting the new password logs out everybody who is using the account.\n\n\
                         The code expires in an hour. If you did not ask for it, ignore this mail:\n\
                         your password stays as it is.\n"
                    ),
                ),
            };
            crate::mail::send(
                smtp,
                &message.server,
                &crate::mail::Mail {
                    to: message.email.clone(),
                    subject: subject.replace("{network}", &message.network),
                    body,
                },
            )
            .await
        }
        VerificationMode::Command => {
            let (program, args) = config.command.split_first().context("empty command")?;
            let mut command = tokio::process::Command::new(program);
            command
                .args(args)
                .env(
                    "FERRIXD_PURPOSE",
                    match message.purpose {
                        Purpose::Verify => "verify",
                        Purpose::Reset => "reset",
                    },
                )
                .env("FERRIXD_ACCOUNT", &message.account)
                .env("FERRIXD_EMAIL", &message.email)
                .env("FERRIXD_CODE", &message.code)
                .env("FERRIXD_NETWORK", &message.network)
                .env("FERRIXD_VERIFY_URL", url.unwrap_or_default())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let status = tokio::time::timeout(Duration::from_secs(30), command.status())
                .await
                .context("verification command timed out")?
                .with_context(|| format!("running {program}"))?;
            if !status.success() {
                bail!("verification command exited with {status}");
            }
            Ok(())
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn wrong_codes_do_not_void_the_code_for_its_owner() {
        let ip = |n: u8| IpAddr::from([192, 0, 2, n]);
        let resets = Resets::default();
        assert!(resets.issue("alice", 7.into(), "THECODE1"));
        for _ in 0..Resets::MAX_FAILURES {
            assert_eq!(resets.check("alice", "WRONGONE", ip(1)), None);
        }
        assert_eq!(resets.check("alice", "THECODE1", ip(1)), None);
        assert_eq!(resets.check("alice", "THECODE1", ip(2)), Some(7.into()));
        // Many sources together do not get to guess on.
        for n in 0..Resets::MAX_FAILURES_TOTAL {
            resets.check("alice", "WRONGONE", ip(10 + n as u8));
        }
        assert_eq!(resets.check("alice", "THECODE1", ip(2)), None);
    }

    #[test]
    fn codes_are_random_hashed_and_case_insensitive() {
        let a = new_code(8).unwrap();
        let b = new_code(8).unwrap();
        assert_eq!(a.len(), 8);
        assert_ne!(a, b);
        assert!(a.bytes().all(|c| CODE_ALPHABET.contains(&c)));
        let stored = hash_code(&a);
        assert!(code_matches(&a.to_ascii_lowercase(), &stored));
        assert!(!code_matches(&b, &stored));
        assert_ne!(stored, a, "the code itself is never stored");
    }

    #[test]
    fn email_syntax_is_conservative() {
        for ok in ["alice@example.org", "a.b+tag@mail.example.co.uk"] {
            assert!(plausible_email(ok), "{ok}");
        }
        for bad in [
            "alice",
            "@example.org",
            "alice@localhost",
            "alice@example.org\r\nRCPT TO:<x@y.z>",
            "a b@example.org",
            "<alice@example.org>",
            "alice@.example.org",
        ] {
            assert!(!plausible_email(bad), "{bad:?}");
        }
    }

    #[test]
    fn registrations_are_rate_limited_per_ip() {
        let reg = Registration::default();
        reg.set_config(RegistrationConfig {
            max_per_ip_per_hour: 2,
            ..RegistrationConfig::default()
        });
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        assert!(reg.allow(ip));
        assert!(reg.allow(ip));
        assert!(!reg.allow(ip));
        assert!(reg.allow("192.0.2.2".parse().unwrap()));
    }

    #[test]
    fn the_requirement_does_not_change_while_something_is_decided_by_it() {
        let reg = Registration::default();
        let require = |required| RegistrationConfig {
            required,
            ..RegistrationConfig::default()
        };
        reg.set_config(require(false));
        let changed = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            reg.with_required(|required| {
                assert!(!required);
                s.spawn(|| {
                    reg.set_config(require(true));
                    changed.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                std::thread::sleep(Duration::from_millis(200));
                assert!(!changed.load(std::sync::atomic::Ordering::SeqCst));
            });
        });
        assert!(reg.with_required(|required| required));
    }

    #[test]
    fn a_refund_gives_back_the_callers_own_place() {
        let reg = Registration::default();
        reg.set_config(RegistrationConfig {
            max_per_ip_per_hour: 2,
            ..RegistrationConfig::default()
        });
        let ip: IpAddr = "192.0.2.1".parse().unwrap();
        let first = reg.reserve(ip).unwrap();
        let second = reg.reserve(ip).unwrap();
        // The first finishes last (busy): its place is given back, the
        // second's (a registration that went through) stays counted.
        reg.refund(ip, first);
        let key = crate::authlimit::source_key(ip);
        let left: Vec<u64> = reg
            .recent
            .get(&key)
            .unwrap()
            .iter()
            .map(|&(_, id)| id)
            .collect();
        assert_eq!(left, vec![second.0]);
        assert!(reg.reserve(ip).is_ok());
        assert!(reg.reserve(ip).is_err());
    }

    #[test]
    fn registrations_are_counted_per_ipv6_prefix() {
        let reg = Registration::default();
        reg.set_config(RegistrationConfig {
            max_per_ip_per_hour: 2,
            ..RegistrationConfig::default()
        });
        assert!(reg.allow("2001:db8:1:2::1".parse().unwrap()));
        assert!(reg.allow("2001:db8:1:2::2".parse().unwrap()));
        // A third address in the same /64 is the same subscriber.
        assert!(!reg.allow("2001:db8:1:2:ffff::3".parse().unwrap()));
        assert!(reg.allow("2001:db8:1:3::1".parse().unwrap()));
        assert_eq!(reg.recent.len(), 2);
    }

    #[tokio::test]
    async fn command_delivery_passes_the_code_in_the_environment() {
        if !std::path::Path::new("/bin/sh").exists() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("code.txt");
        let config = RegistrationConfig {
            verification: VerificationMode::Command,
            command: vec![
                "/bin/sh".to_owned(),
                "-c".to_owned(),
                format!(
                    "printf '%s %s %s %s' \"$FERRIXD_ACCOUNT\" \"$FERRIXD_EMAIL\" \"$FERRIXD_CODE\" \"$FERRIXD_VERIFY_URL\" > {}",
                    out.display()
                ),
            ],
            verify_url: Some("https://x.test/v?a={account}&c={code}".to_owned()),
            ..RegistrationConfig::default()
        };
        deliver(
            &config,
            &CodeMessage {
                server: "irc.test".to_owned(),
                purpose: Purpose::Verify,
                network: "Net".to_owned(),
                account: "al ice".to_owned(),
                email: "a@b.test".to_owned(),
                code: "ABC123".to_owned(),
            },
        )
        .await
        .unwrap();
        let written = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            written,
            "al ice a@b.test ABC123 https://x.test/v?a=al%20ice&c=ABC123"
        );
    }
}
