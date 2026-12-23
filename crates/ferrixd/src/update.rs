//! The update check (`[updates]`): tells operators that a newer release
//! exists. It never downloads or installs anything.
//!
//! The server fetches a small public JSON file (the *release manifest*,
//! published with the documentation) and compares the versions in it with its
//! own. The request says nothing about this server: no version, no name, no
//! identifier, no cookie or conditional header that could serve as one.
//! Design note: `docs/adr/0007-update-check.md`.
//!
//! The check runs in its own task. Whatever goes wrong there (no network, a
//! slow or broken answer, a rate limit) is logged at `debug` and retried
//! later; it cannot hold up the start, the shutdown or any client.

use std::cmp::Ordering;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as Memory};
use std::time::Duration;

use parking_lot::{Mutex, RwLock};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::config::UpdatesConfig;
use crate::netclient::{Limits, request};
use crate::state::{Server, now_unix};

/// The manifest published with the documentation of every release.
pub const DEFAULT_SOURCE: &str = "https://ferrixd.github.io/ferrixd/releases.json";

/// Limits of the one request: the manifest is a few kilobytes.
const LIMITS: Limits = Limits {
    timeout: Duration::from_secs(10),
    max_body: 256 * 1024,
};

/// Most releases read from a manifest.
const MAX_RELEASES: usize = 500;

/// The first retry after a failed check; later ones double up to the interval.
const RETRY: Duration = Duration::from_secs(60 * 60);

// ---------------------------------------------------------------------------
// Versions
// ---------------------------------------------------------------------------

/// A semantic version (build metadata is accepted and ignored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    /// Dot-separated pre-release identifiers; empty for a stable release.
    pre: Vec<String>,
}

impl Version {
    /// Parse `1.13.0`, `v1.13.0-rc.1`, …; `None` for anything else.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        if text.len() > 64 {
            return None;
        }
        let text = text.strip_prefix('v').unwrap_or(text);
        let (text, build) = match text.split_once('+') {
            Some((text, build)) => (text, Some(build)),
            None => (text, None),
        };
        let (core, pre) = match text.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (text, None),
        };
        let identifiers = |part: &str| -> Option<Vec<String>> {
            part.split('.')
                .map(|id| {
                    let ok = !id.is_empty()
                        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
                    ok.then(|| id.to_owned())
                })
                .collect()
        };
        if let Some(build) = build {
            identifiers(build)?;
        }
        let number = |part: &str| -> Option<u64> {
            let plain = !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part == "0" || !part.starts_with('0'));
            plain.then(|| part.parse().ok()).flatten()
        };
        let pre = match pre {
            Some(pre) => identifiers(pre)?,
            None => Vec::new(),
        };
        if pre
            .iter()
            .any(|id| numeric(id) && id.len() > 1 && id.starts_with('0'))
        {
            return None;
        }
        let mut numbers = core.split('.');
        let version = Self {
            major: number(numbers.next()?)?,
            minor: number(numbers.next()?)?,
            patch: number(numbers.next()?)?,
            pre,
        };
        numbers.next().is_none().then_some(version)
    }

    /// The version of this build.
    #[must_use]
    pub fn running() -> Self {
        Self::parse(env!("CARGO_PKG_VERSION")).unwrap_or(Self {
            major: 0,
            minor: 0,
            patch: 0,
            pre: Vec::new(),
        })
    }

    /// Whether this is a pre-release (`-rc.1`).
    #[must_use]
    pub fn is_prerelease(&self) -> bool {
        !self.pre.is_empty()
    }

    /// The minor line, e.g. `1.13`.
    #[must_use]
    pub fn line(&self) -> String {
        format!("{}.{}", self.major, self.minor)
    }
}

/// Whether a pre-release identifier is a number.
fn numeric(id: &str) -> bool {
    id.bytes().all(|b| b.is_ascii_digit())
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if !self.pre.is_empty() {
            write!(f, "-{}", self.pre.join("."))?;
        }
        Ok(())
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        let core = |v: &Self| (v.major, v.minor, v.patch);
        core(self).cmp(&core(other)).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let order = match (numeric(a), numeric(b)) {
                            // Without leading zeros, the longer one is larger.
                            (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
                            (true, false) => Ordering::Less,
                            (false, true) => Ordering::Greater,
                            (false, false) => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// ---------------------------------------------------------------------------
// The manifest
// ---------------------------------------------------------------------------

/// The manifest as published. Unknown fields are ignored, so it can grow.
#[derive(Debug, Deserialize)]
struct Manifest {
    schema: u32,
    releases: Vec<ManifestRelease>,
    /// Minor line → the last day it gets security fixes (`YYYY-MM-DD`);
    /// `null` for the current line.
    #[serde(default)]
    support: std::collections::HashMap<String, Option<String>>,
}

#[derive(Debug, Deserialize)]
struct ManifestRelease {
    version: String,
    #[serde(default)]
    security: bool,
    #[serde(default)]
    plugin_abi: Option<u32>,
}

/// What a manifest says about the running version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Findings {
    /// The newest release this check may announce (perhaps the running one).
    pub latest: Version,
    /// Whether `latest` is newer than the running version.
    pub available: bool,
    /// The newest release of the running minor line, if newer than the
    /// running version: the smallest step that brings all its fixes.
    pub line_latest: Option<Version>,
    /// Whether any newer release fixes a security problem.
    pub security: bool,
    /// Why the upgrade needs a look first; empty for a drop-in one.
    pub attention: Vec<String>,
    /// The last day the running line gets security fixes, once superseded.
    pub support_ends: Option<String>,
    /// The running line is not among the supported ones, or no longer.
    pub unsupported: bool,
}

/// `YYYY-MM-DD`, the only free text of the manifest that is shown.
fn plausible_date(text: &str) -> bool {
    text.len() == 10
        && text.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

/// Read a manifest and compare it with `running`. `today` is `YYYY-MM-DD`,
/// in UTC: a manifest may be older than the end of a support window in it.
///
/// # Errors
///
/// A description of what is wrong with a malformed manifest.
pub fn evaluate(
    body: &[u8],
    running: &Version,
    running_abi: u32,
    include_prereleases: bool,
    today: &str,
) -> Result<Findings, String> {
    let manifest: Manifest =
        serde_json::from_slice(body).map_err(|e| format!("malformed release manifest: {e}"))?;
    if manifest.schema != 1 {
        return Err(format!(
            "unknown release manifest schema {}",
            manifest.schema
        ));
    }
    if manifest.releases.len() > MAX_RELEASES {
        return Err("the release manifest lists too many releases".to_owned());
    }
    let mut releases = Vec::with_capacity(manifest.releases.len());
    for release in manifest.releases {
        let version = Version::parse(&release.version)
            .ok_or_else(|| "the release manifest holds an invalid version".to_owned())?;
        if include_prereleases || !version.is_prerelease() {
            releases.push((version, release.security, release.plugin_abi));
        }
    }
    releases.sort_by(|a, b| a.0.cmp(&b.0));
    let Some((latest, _, latest_abi)) = releases.last().cloned() else {
        return Err("the release manifest lists no release".to_owned());
    };
    let available = latest > *running;
    let newer = || releases.iter().filter(|(v, _, _)| v > running);
    let mut attention = Vec::new();
    if available {
        if latest.major != running.major {
            attention.push(format!(
                "{latest} is a new major version with incompatible changes"
            ));
        }
        if let Some(abi) = latest_abi.filter(|abi| *abi != running_abi) {
            attention.push(format!(
                "the plugin ABI changes from {running_abi} to {abi}"
            ));
        }
    }
    let line = running.line();
    let support = manifest.support.get(&line);
    let support_ends = support
        .cloned()
        .flatten()
        .filter(|date| plausible_date(date));
    let ended = support_ends.as_deref().is_some_and(|date| date < today);
    Ok(Findings {
        available,
        line_latest: newer()
            .filter(|(v, _, _)| v.line() == line)
            .map(|(v, _, _)| v.clone())
            .next_back()
            .filter(|v| *v != latest),
        security: newer().any(|(_, security, _)| *security),
        attention,
        support_ends,
        unsupported: available && !manifest.support.is_empty() && (support.is_none() || ended),
        latest,
    })
}

impl Findings {
    /// One line for the log and for operators; `None` when up to date.
    #[must_use]
    pub fn summary(&self, running: &Version) -> Option<String> {
        if !self.available {
            return None;
        }
        let mut text = format!(
            "ferrixd {} is available (this server runs {running})",
            self.latest
        );
        if self.security {
            text.push_str("; it includes security fixes");
        }
        if let Some(line) = &self.line_latest {
            text.push_str(&format!("; the newest {} release is {line}", line.line()));
        }
        for note in &self.attention {
            text.push_str("; ");
            text.push_str(note);
        }
        if self.unsupported {
            text.push_str(&format!("; {} is no longer supported", running.line()));
        } else if let Some(date) = &self.support_ends {
            text.push_str(&format!(
                "; {} gets security fixes until {date}",
                running.line()
            ));
        }
        Some(text)
    }
}

// ---------------------------------------------------------------------------
// The checker
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct State {
    findings: Option<Findings>,
    last_success: Option<u64>,
    last_attempt: Option<u64>,
    last_error: Option<String>,
    failures: u32,
    /// The version operators were told about, so each is announced once.
    announced: Option<Version>,
}

/// The update checker's settings and last result (part of [`Server`]).
#[derive(Debug, Default)]
pub struct Updates {
    config: RwLock<UpdatesConfig>,
    state: Mutex<State>,
    changed: Notify,
    /// Requests started, for tests that nothing was sent.
    requests: AtomicU64,
}

impl Updates {
    /// Install the `[updates]` settings (startup, `REHASH`).
    pub fn set_config(&self, config: UpdatesConfig) {
        let mut current = self.config.write();
        if *current == config {
            return;
        }
        if !config.enabled || !same_question(&current, &config) {
            *self.state.lock() = State::default();
        }
        *current = config;
        drop(current);
        self.changed.notify_one();
    }

    /// The current settings.
    #[must_use]
    pub fn config(&self) -> UpdatesConfig {
        self.config.read().clone()
    }

    /// How many requests were started.
    #[must_use]
    pub fn requests(&self) -> u64 {
        self.requests.load(Memory::Relaxed)
    }

    /// The last successful result.
    #[must_use]
    pub fn findings(&self) -> Option<Findings> {
        self.state.lock().findings.clone()
    }

    /// The line an operator gets when logging in, if there is news and
    /// `notify_operators` is on.
    #[must_use]
    pub fn operator_notice(&self) -> Option<String> {
        if !self.config.read().notify_operators {
            return None;
        }
        self.findings()?.summary(&Version::running())
    }

    /// For `ferrixd ctl` and the dashboard.
    #[must_use]
    pub fn status(&self) -> Value {
        let config = self.config();
        let state = self.state.lock();
        let mut out = json!({
            "enabled": config.enabled,
            "running": Version::running().to_string(),
            "last_check": state.last_success,
            "last_attempt": state.last_attempt,
            "last_error": state.last_error,
        });
        if let Some(found) = &state.findings {
            out["latest"] = json!(found.latest.to_string());
            out["available"] = json!(found.available);
            out["security"] = json!(found.security);
            out["line_latest"] = json!(found.line_latest.as_ref().map(ToString::to_string));
            out["attention"] = json!(found.attention);
            out["support_ends"] = json!(found.support_ends);
            out["supported"] = json!(!found.unsupported);
        }
        out
    }

    /// When the last successful check was, for `/metrics`.
    #[must_use]
    pub fn last_success(&self) -> Option<u64> {
        self.state.lock().last_success
    }

    /// Failed checks since the last success, for `/metrics`. `None` while
    /// the check is off.
    #[must_use]
    pub fn failures(&self) -> Option<u32> {
        let enabled = self.config.read().enabled;
        enabled.then(|| self.state.lock().failures)
    }
}

/// Whether a result obtained under `a` also answers for `b`. One from another
/// source, or under other rules, says nothing.
fn same_question(a: &UpdatesConfig, b: &UpdatesConfig) -> bool {
    a.enabled == b.enabled && a.source == b.source && a.include_prereleases == b.include_prereleases
}

/// Fetch and evaluate the manifest once (the task, and `ctl update-check`).
///
/// # Errors
///
/// What went wrong, in one line.
pub async fn check(server: &Arc<Server>) -> Result<Findings, String> {
    let updates = &server.updates;
    let config = updates.config();
    updates.requests.fetch_add(1, Memory::Relaxed);
    updates.state.lock().last_attempt = Some(now_unix());
    let result = async {
        // A fixed agent without a version: the request must be the same
        // from every server.
        let headers = [("User-Agent", "ferrixd"), ("Accept", "application/json")];
        let response = request("GET", &config.source, &headers, None, LIMITS)
            .await
            .map_err(|e| format!("fetching the release manifest: {e}"))?;
        if response.status != 200 {
            return Err(format!(
                "the release source answered with status {}",
                response.status
            ));
        }
        evaluate(
            &response.body,
            &Version::running(),
            crate::plugin::ABI_VERSION,
            config.include_prereleases,
            &crate::state::format_datetime(now_unix())[..10],
        )
    }
    .await;

    let (announce, notify) = {
        // Held until the result is stored, so that no `REHASH` comes between.
        // (`set_config` takes the two locks in the same order.)
        let current = updates.config.read();
        if !same_question(&current, &config) {
            return Err("the settings changed during the check".to_owned());
        }
        let mut state = updates.state.lock();
        let text = match &result {
            Ok(findings) => {
                state.findings = Some(findings.clone());
                state.last_success = Some(now_unix());
                state.last_error = None;
                state.failures = 0;
                let news = findings.available && state.announced.as_ref() != Some(&findings.latest);
                if news {
                    state.announced = Some(findings.latest.clone());
                }
                news.then(|| findings.summary(&Version::running()))
                    .flatten()
            }
            Err(err) => {
                state.last_error = Some(err.clone());
                state.failures = state.failures.saturating_add(1);
                None
            }
        };
        (text, current.notify_operators)
    };
    if let (Some(text), Ok(findings)) = (announce, &result) {
        if findings.security {
            warn!(event = "update.available", latest = %findings.latest, security = true, "{text}");
        } else {
            info!(event = "update.available", latest = %findings.latest, security = false, "{text}");
        }
        if notify {
            server.notice_opers(&text);
        }
    }
    result
}

/// The background task: a first check shortly after the start, then one per
/// interval. Follows `REHASH`; waits without any request while disabled.
pub async fn run(server: Arc<Server>) {
    run_with(server, (Duration::from_secs(5), Duration::from_secs(60))).await;
}

/// [`run`], with the first check at a random moment in `first`.
pub async fn run_with(server: Arc<Server>, first: (Duration, Duration)) {
    let mut wait = crate::background::between(first.0, first.1);
    loop {
        let config = server.updates.config();
        if !config.enabled {
            server.updates.changed.notified().await;
            wait = crate::background::between(first.0, first.1);
            continue;
        }
        // `biased`: a change that comes as the timer fires wins.
        tokio::select! {
            biased;
            () = server.updates.changed.notified() => {
                wait = crate::background::between(first.0, first.1);
                continue;
            }
            () = tokio::time::sleep(wait) => {}
        }
        // A `REHASH` in between has stored its settings, and notifies next.
        if server.updates.config() != config {
            continue;
        }
        // Turning the check off (or changing it) ends a running request.
        let outcome = tokio::select! {
            biased;
            () = server.updates.changed.notified() => {
                wait = crate::background::between(first.0, first.1);
                continue;
            }
            outcome = check(&server) => outcome,
        };
        let interval = server.updates.config().interval();
        wait = match outcome {
            Ok(_) => crate::background::jitter(interval),
            Err(err) => {
                debug!(event = "update.check_failed", %err, "update check failed");
                let failures = server.updates.state.lock().failures;
                crate::background::jitter(crate::background::backoff(failures, RETRY, interval))
            }
        };
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// On a day when every line of `MANIFEST` has support.
    fn evaluate(
        body: &[u8],
        running: &Version,
        abi: u32,
        prereleases: bool,
    ) -> Result<Findings, String> {
        super::evaluate(body, running, abi, prereleases, "2026-12-22")
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    #[test]
    fn versions_order_as_semver_says() {
        // The example of semver.org, section 11, and a few more.
        let ascending = [
            "0.9.9",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
            "1.9.1",
            "1.10.0",
            "2.0.0",
        ];
        for pair in ascending.windows(2) {
            assert!(v(pair[0]) < v(pair[1]), "{} < {}", pair[0], pair[1]);
        }
        assert_eq!(v("v1.2.3+build.5"), v("1.2.3"));
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.02.3",
            "1.2.x",
            "1.2.3-",
            "1.2.3-a..b",
            "1.2.3 ",
            "1.2.3-\r\nX",
            "+1.2.3",
            "1.2.3+",
        ] {
            assert_eq!(Version::parse(bad), None, "{bad:?}");
        }
    }

    const MANIFEST: &str = r#"{
        "schema": 1,
        "generated": "ignored",
        "releases": [
            {"version": "1.12.0", "date": "2026-12-22", "plugin_abi": 4},
            {"version": "1.14.0-rc.1", "plugin_abi": 5},
            {"version": "1.13.0", "plugin_abi": 5},
            {"version": "1.12.1", "security": true, "plugin_abi": 4},
            {"version": "1.9.1", "plugin_abi": 4}
        ],
        "support": {"1.13": null, "1.12": "2027-03-22"}
    }"#;

    #[test]
    fn a_newer_release_is_found_with_what_matters_about_it() {
        let found = evaluate(MANIFEST.as_bytes(), &v("1.12.0"), 4, false).unwrap();
        assert_eq!(found.latest, v("1.13.0"), "no pre-release");
        assert!(found.available && found.security);
        assert_eq!(found.line_latest, Some(v("1.12.1")));
        assert_eq!(found.attention, ["the plugin ABI changes from 4 to 5"]);
        assert_eq!(found.support_ends.as_deref(), Some("2027-03-22"));
        assert!(!found.unsupported);
        let text = found.summary(&v("1.12.0")).unwrap();
        assert!(text.contains("1.13.0 is available"), "{text}");
        assert!(text.contains("security fixes"), "{text}");

        // The fix is behind it already.
        let found = evaluate(MANIFEST.as_bytes(), &v("1.12.1"), 4, false).unwrap();
        assert!(found.available && !found.security);
        assert_eq!(found.line_latest, None);

        let found = evaluate(MANIFEST.as_bytes(), &v("1.13.0"), 5, false).unwrap();
        assert!(!found.available);
        assert_eq!(found.summary(&v("1.13.0")), None);

        let found = evaluate(MANIFEST.as_bytes(), &v("1.13.0"), 5, true).unwrap();
        assert_eq!(found.latest, v("1.14.0-rc.1"), "opted in");

        let found = evaluate(MANIFEST.as_bytes(), &v("1.8.2"), 4, false).unwrap();
        assert!(found.unsupported);
    }

    #[test]
    fn support_ends_after_its_last_day_even_in_an_old_manifest() {
        let on =
            |today| super::evaluate(MANIFEST.as_bytes(), &v("1.12.0"), 4, false, today).unwrap();
        assert!(!on("2027-03-22").unsupported);
        let after = on("2027-03-23");
        assert!(after.unsupported);
        let text = after.summary(&v("1.12.0")).unwrap();
        assert!(text.contains("1.12 is no longer supported"), "{text}");
    }

    #[test]
    fn numeric_identifiers_have_no_leading_zeros_and_no_upper_limit() {
        assert_eq!(Version::parse("1.14.0-rc.01"), None);
        assert!(Version::parse("1.14.0-rc.0").is_some());
        assert!(Version::parse("1.14.0-rc.0a").is_some());
        assert!(Version::parse("1.14.0+001").is_some());
        assert!(v("1.14.0-99999999999999999999") < v("1.14.0-100000000000000000000"));
    }

    #[test]
    fn a_malformed_manifest_is_refused() {
        for bad in [
            "",
            "<html>",
            "[]",
            r#"{"schema":2,"releases":[{"version":"9.0.0"}]}"#,
            r#"{"schema":1,"releases":[]}"#,
            r#"{"schema":1,"releases":[{"version":"9.0.0-rc.1"}]}"#,
            r#"{"schema":1,"releases":[{"version":"9.0"}]}"#,
            r#"{"schema":1,"releases":[{"version":"9.0.0\r\nKILL x"}]}"#,
        ] {
            assert!(
                evaluate(bad.as_bytes(), &v("1.0.0"), 4, false).is_err(),
                "{bad}"
            );
        }
        // Text from the manifest never reaches a protocol line.
        let sly =
            r#"{"schema":1,"releases":[{"version":"9.0.0"}],"support":{"1.0":"x\r\nKILL y"}}"#;
        let found = evaluate(sly.as_bytes(), &v("1.0.0"), 4, false).unwrap();
        assert_eq!(found.support_ends, None);
    }
}
