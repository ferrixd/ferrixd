//! Optional reporting to a directory service (`[reporting]`), off by default.
//!
//! Two independent switches, each with its own identity so that the service
//! cannot join them by it:
//!
//! - `[reporting.heartbeat]`: an "I am alive" signal with coarse, anonymous
//!   figures for statistics;
//! - `[reporting.listing]`: advertises this server, with what the operator
//!   wrote in the configuration, in a public server list.
//!
//! Nothing is sent unless one of them is enabled. The wire protocol is
//! `docs/reference/reporting-protocol.md`, the reasoning
//! `docs/adr/0008-reporting-protocol.md`.
//!
//! An identity is a random Ed25519 key made when a switch is first used: the
//! instance ID is a hash of its public half, every report is signed with it,
//! and nothing about the host goes into it. A listing's address is verified
//! by the service connecting to it and asking for a signature
//! (`LISTING CHALLENGE <nonce>`, [`Reporting::prove`]).

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use parking_lot::{Mutex, RwLock};
use ring::signature::{Ed25519KeyPair, KeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::config::ReportingConfig;
use crate::netclient::{Limits, Url, request};
use crate::state::{Server, now_unix};

/// The protocol version in the request paths and signatures.
pub const PROTOCOL: u32 = 1;

const LIMITS: Limits = Limits {
    timeout: Duration::from_secs(10),
    max_body: 16 * 1024,
};

/// First retry after a failure; doubles up to the configured interval.
const RETRY: Duration = Duration::from_secs(60);

/// What a report is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The anonymous "I am alive" signal.
    Heartbeat,
    /// The public listing.
    Listing,
}

impl Kind {
    /// Both kinds.
    pub const ALL: [Self; 2] = [Self::Heartbeat, Self::Listing];

    /// The name used in the configuration, `ctl`, logs and metrics.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Heartbeat => "heartbeat",
            Self::Listing => "listing",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }

    fn method(self) -> &'static str {
        match self {
            Self::Heartbeat => "POST",
            Self::Listing => "PUT",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Heartbeat => 0,
            Self::Listing => 1,
        }
    }

    fn enabled(self, config: &ReportingConfig) -> bool {
        match self {
            Self::Heartbeat => config.heartbeat.enabled,
            Self::Listing => config.listing.enabled,
        }
    }
}

// ---------------------------------------------------------------------------
// Identity
// ---------------------------------------------------------------------------

/// A signing key and the instance ID derived from it.
struct Identity {
    key: Ed25519KeyPair,
}

impl Identity {
    fn from_pkcs8(der: &[u8]) -> Result<Self, String> {
        Ed25519KeyPair::from_pkcs8(der)
            .map(|key| Self { key })
            .map_err(|_| "the reporting state file holds an invalid key".to_owned())
    }

    fn public(&self) -> String {
        B64.encode(self.key.public_key().as_ref())
    }

    /// The first 16 bytes of the public key's SHA-256, in hex.
    fn id(&self) -> String {
        Sha256::digest(self.key.public_key().as_ref())
            .iter()
            .take(16)
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn sign(&self, text: &str) -> String {
        B64.encode(self.key.sign(text.as_bytes()).as_ref())
    }
}

/// The state file: `{"heartbeat": "<PKCS#8, base64>", "listing": …}`.
fn read_keys(path: &Path) -> Result<serde_json::Map<String, Value>, String> {
    match std::fs::read(path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("reading {}: {e}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(e) => Err(format!("reading {}: {e}", path.display())),
    }
}

/// Replace the state file in one step, readable by its owner only.
fn write_keys(path: &Path, keys: &serde_json::Map<String, Value>) -> Result<(), String> {
    use std::io::Write as _;
    let fail = |e: std::io::Error| format!("writing {}: {e}", path.display());
    let mut staged = path.to_path_buf().into_os_string();
    staged.push(".new");
    let staged = std::path::PathBuf::from(staged);
    let _ = std::fs::remove_file(&staged);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = options.open(&staged).map_err(fail)?;
    file.write_all(Value::Object(keys.clone()).to_string().as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(fail)?;
    drop(file);
    std::fs::rename(&staged, path).map_err(fail)
}

/// The stored identity for `kind`, if there is one.
fn stored_identity(path: &Path, kind: Kind) -> Result<Option<Identity>, String> {
    let keys = read_keys(path)?;
    let Some(encoded) = keys.get(kind.name()).and_then(Value::as_str) else {
        return Ok(None);
    };
    let der = B64
        .decode(encoded)
        .map_err(|_| "the reporting state file holds an invalid key".to_owned())?;
    Identity::from_pkcs8(&der).map(Some)
}

/// The identity for `kind`, made and stored on first use.
fn ensure_identity(path: &Path, kind: Kind) -> Result<Identity, String> {
    if let Some(identity) = stored_identity(path, kind)? {
        return Ok(identity);
    }
    let der = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
        .map_err(|_| "generating an instance key failed".to_owned())?;
    let identity = Identity::from_pkcs8(der.as_ref())?;
    let mut keys = read_keys(path)?;
    keys.insert(kind.name().to_owned(), json!(B64.encode(der.as_ref())));
    write_keys(path, &keys)?;
    info!(
        event = "reporting.identity",
        kind = kind.name(),
        "generated a random instance ID"
    );
    Ok(identity)
}

// ---------------------------------------------------------------------------
// Payloads
// ---------------------------------------------------------------------------

/// The range `count` falls into. Ranges, never exact figures, are sent.
#[must_use]
pub fn count_bucket(count: usize) -> &'static str {
    match count {
        0 => "0",
        1..=9 => "1-9",
        10..=49 => "10-49",
        50..=199 => "50-199",
        200..=999 => "200-999",
        1000..=4999 => "1000-4999",
        _ => "5000+",
    }
}

/// The range an uptime falls into.
#[must_use]
pub fn uptime_bucket(secs: u64) -> &'static str {
    match secs / 86_400 {
        0 => "<1d",
        1..=6 => "1-6d",
        7..=29 => "7-29d",
        _ => "30d+",
    }
}

/// The complete body of a report, without the instance ID.
fn payload(server: &Server, config: &ReportingConfig, kind: Kind) -> Value {
    match kind {
        Kind::Heartbeat => {
            let mut features = Vec::new();
            for (name, on) in [
                ("calls", server.cap_available(crate::cap::Cap::Calls)),
                ("federation", !server.configured_link_names().is_empty()),
                ("persistence", server.persistence_path().is_some()),
                ("plugins", server.plugins().is_some()),
                ("uploads", server.filehost.get().is_some()),
            ] {
                if on {
                    features.push(name);
                }
            }
            json!({
                "protocol": PROTOCOL,
                "version": env!("CARGO_PKG_VERSION"),
                "plugin_abi": crate::plugin::ABI_VERSION,
                "os": std::env::consts::OS,
                "uptime": uptime_bucket(server.uptime_secs()),
                "users": count_bucket(server.registered_count()),
                "channels": count_bucket(server.channel_count()),
                "features": features,
            })
        }
        Kind::Listing => {
            let listing = &config.listing;
            json!({
                "protocol": PROTOCOL,
                "name": listing.name,
                "description": listing.description,
                "address": listing.address,
                "tls": listing.tls,
                "website": listing.website,
                "contact": listing.contact,
                "tags": listing.tags,
            })
        }
    }
}

/// Where requests for `kind` go.
fn endpoint(config: &ReportingConfig, kind: Kind) -> String {
    format!(
        "{}/v{PROTOCOL}/{}",
        config.url.trim_end_matches('/'),
        kind.name()
    )
}

/// The text a request's signature covers.
fn signed_text(method: &str, path: &str, timestamp: u64, body: &[u8]) -> String {
    let digest: String = Sha256::digest(body)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    format!("ferrixd-report-v{PROTOCOL}\n{method}\n{path}\n{timestamp}\n{digest}")
}

/// The timestamp for the next request: the time, but later than that of the
/// request before it. A service takes no timestamp twice from one key, and
/// delisting may follow a report within the same second.
fn next_timestamp(last: &Mutex<u64>, now: u64) -> u64 {
    let mut last = last.lock();
    // Far ahead means the clock was set back; services allow 5 minutes.
    *last = if *last > now.saturating_add(60) {
        now
    } else {
        now.max(last.saturating_add(1))
    };
    *last
}

/// Sign and send one request.
async fn send(
    config: &ReportingConfig,
    identity: &Identity,
    method: &str,
    url: &str,
    body: &[u8],
) -> Result<(), String> {
    let path = Url::parse(url).map_err(|e| e.to_string())?.path;
    static LAST: Mutex<u64> = Mutex::new(0);
    let timestamp = next_timestamp(&LAST, now_unix());
    let signature = identity.sign(&signed_text(method, &path, timestamp, body));
    let (key, timestamp) = (identity.public(), timestamp.to_string());
    // The version is in the heartbeat where it belongs, and nowhere else.
    let mut headers = vec![
        ("User-Agent", "ferrixd"),
        ("Content-Type", "application/json"),
        ("Ferrixd-Key", key.as_str()),
        ("Ferrixd-Timestamp", timestamp.as_str()),
        ("Ferrixd-Signature", signature.as_str()),
    ];
    let bearer = match &config.token_env {
        None => None,
        Some(var) => Some(
            std::env::var(var)
                .map(|token| format!("Bearer {}", token.trim()))
                .map_err(|_| format!("the reporting token variable ${var} is not set"))?,
        ),
    };
    if let Some(bearer) = &bearer {
        headers.push(("Authorization", bearer.as_str()));
    }
    let response = request(method, url, &headers, Some(body), LIMITS)
        .await
        .map_err(|e| e.to_string())?;
    if response.is_success() {
        Ok(())
    } else {
        Err(format!(
            "the service answered with status {}",
            response.status
        ))
    }
}

// ---------------------------------------------------------------------------
// The reporter
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct Progress {
    last_success: Option<u64>,
    last_attempt: Option<u64>,
    last_error: Option<String>,
    failures: u32,
}

/// Reporting settings and progress (part of [`Server`]).
#[derive(Debug, Default)]
pub struct Reporting {
    config: RwLock<ReportingConfig>,
    progress: Mutex<[Progress; 2]>,
    changed: [Notify; 2],
    /// Serialises access to the state file.
    file: Mutex<()>,
}

impl Reporting {
    /// Install the `[reporting]` settings (startup, `REHASH`).
    pub fn set_config(&self, config: ReportingConfig) {
        let mut current = self.config.write();
        if *current == config {
            return;
        }
        *current = config;
        drop(current);
        for changed in &self.changed {
            changed.notify_one();
        }
    }

    /// The current settings.
    #[must_use]
    pub fn config(&self) -> ReportingConfig {
        self.config.read().clone()
    }

    fn state_file(config: &ReportingConfig) -> Result<&Path, String> {
        config
            .state_file
            .as_deref()
            .ok_or_else(|| "[reporting] state_file is not set".to_owned())
    }

    /// `kind` → last success (Unix seconds), for `/metrics`. Empty while
    /// nothing is enabled.
    #[must_use]
    pub fn last_success(&self) -> Vec<(&'static str, u64)> {
        let config = self.config.read();
        let progress = self.progress.lock();
        Kind::ALL
            .into_iter()
            .filter(|k| k.enabled(&config))
            .map(|k| {
                let last = progress[k.index()].last_success.unwrap_or(0);
                (k.name(), last)
            })
            .collect()
    }

    /// The answer to `LISTING CHALLENGE <nonce>`: instance ID, public key and
    /// a signature over the nonce and the address this server is configured
    /// to be listed under. `None` unless listing is enabled and the nonce is
    /// well-formed, so the server signs nothing else.
    #[must_use]
    pub fn prove(&self, nonce: &str) -> Option<(String, String, String)> {
        let config = self.config();
        let plain =
            (16..=64).contains(&nonce.len()) && nonce.bytes().all(|b| b.is_ascii_alphanumeric());
        if !config.listing.enabled || !plain {
            return None;
        }
        let _file = self.file.lock();
        let identity = stored_identity(config.state_file.as_deref()?, Kind::Listing).ok()??;
        let text = format!(
            "ferrixd-listing-proof-v{PROTOCOL}\n{nonce}\n{}",
            config.listing.address
        );
        Some((identity.id(), identity.public(), identity.sign(&text)))
    }

    /// `ctl reporting status`.
    #[must_use]
    pub fn status(&self) -> Value {
        let config = self.config();
        let progress = self.progress.lock().clone();
        let mut out = json!({"url": config.url, "interval_hours": config.interval_hours});
        for kind in Kind::ALL {
            let p = &progress[kind.index()];
            out[kind.name()] = json!({
                "enabled": kind.enabled(&config),
                "last_success": p.last_success,
                "last_attempt": p.last_attempt,
                "last_error": p.last_error,
                "failures_in_a_row": p.failures,
            });
        }
        out
    }
}

/// The body to send for `kind`: the payload plus the instance ID.
fn report_body(server: &Server, config: &ReportingConfig, kind: Kind, instance: &str) -> Value {
    let mut body = payload(server, config, kind);
    body["instance"] = json!(instance);
    body
}

/// Send one report now.
async fn report(server: &Arc<Server>, config: &ReportingConfig, kind: Kind) -> Result<(), String> {
    let reporting = &server.reporting;
    reporting.progress.lock()[kind.index()].last_attempt = Some(now_unix());
    let result = async {
        let identity = {
            let _file = reporting.file.lock();
            ensure_identity(Reporting::state_file(config)?, kind)?
        };
        let body = report_body(server, config, kind, &identity.id()).to_string();
        let url = endpoint(config, kind);
        send(config, &identity, kind.method(), &url, body.as_bytes()).await
    }
    .await;
    let mut progress = reporting.progress.lock();
    let p = &mut progress[kind.index()];
    match &result {
        Ok(()) => {
            p.last_success = Some(now_unix());
            p.last_error = None;
            p.failures = 0;
        }
        Err(err) => {
            p.last_error = Some(err.clone());
            p.failures = p.failures.saturating_add(1);
        }
    }
    drop(progress);
    let outcome = if result.is_ok() { "sent" } else { "failed" };
    server.metrics.labelled.incr(
        "reports_total",
        "Reports to the directory service, by kind and outcome",
        "report",
        &format!("{}_{outcome}", kind.name()),
    );
    result
}

/// The background task for `kind`. Sends nothing while the switch is off;
/// turning it off ends a request in progress.
pub async fn run(server: Arc<Server>, kind: Kind) {
    run_with(
        server,
        kind,
        (Duration::from_secs(30), Duration::from_secs(300)),
        RETRY,
    )
    .await;
}

/// [`run`], with the first report at a random moment in `first` and retries
/// starting at `retry`.
pub async fn run_with(
    server: Arc<Server>,
    kind: Kind,
    first: (Duration, Duration),
    retry: Duration,
) {
    let changed = &server.reporting.changed[kind.index()];
    let start = || crate::background::between(first.0, first.1);
    let mut wait = start();
    let mut announced = false;
    loop {
        let config = server.reporting.config();
        if !kind.enabled(&config) {
            if announced {
                info!(
                    event = "reporting.off",
                    kind = kind.name(),
                    "reporting stopped"
                );
                announced = false;
            }
            changed.notified().await;
            wait = start();
            continue;
        }
        if !announced {
            info!(event = "reporting.on", kind = kind.name(), url = %config.url, "reporting to the directory service");
            announced = true;
        }
        // `biased`: a change that comes as the timer fires wins.
        tokio::select! {
            biased;
            () = changed.notified() => { wait = start(); continue; }
            () = tokio::time::sleep(wait) => {}
        }
        // A `REHASH` in between has stored its settings, and notifies next.
        if server.reporting.config() != config {
            continue;
        }
        let outcome = tokio::select! {
            biased;
            () = changed.notified() => { wait = start(); continue; }
            outcome = report(&server, &config, kind) => outcome,
        };
        wait = match outcome {
            Ok(()) => {
                debug!(event = "reporting.sent", kind = kind.name(), "report sent");
                crate::background::jitter(config.interval())
            }
            Err(err) => {
                let failures = server.reporting.progress.lock()[kind.index()].failures;
                // Once per outage at `warn`; the repeats are not news.
                if failures == 1 {
                    warn!(event = "reporting.failed", kind = kind.name(), %err, "report failed; retrying in the background");
                } else {
                    debug!(event = "reporting.failed", kind = kind.name(), %err, failures, "report failed");
                }
                crate::background::jitter(crate::background::backoff(
                    failures,
                    retry,
                    config.interval(),
                ))
            }
        };
    }
}

/// `ferrixd ctl reporting …`.
///
/// # Errors
///
/// A usage error, or why the operation failed.
pub async fn control(server: &Arc<Server>, args: &[String]) -> Result<Value, String> {
    let usage = "usage: reporting status|preview|delist|reset-id [heartbeat|listing]";
    let reporting = &server.reporting;
    let config = reporting.config();
    match args.first().map_or("status", String::as_str) {
        "status" => Ok(reporting.status()),
        "preview" => {
            let mut out = json!({});
            for kind in Kind::ALL {
                let instance = {
                    let _file = reporting.file.lock();
                    match &config.state_file {
                        Some(path) => stored_identity(path, kind)?.map(|i| i.id()),
                        None => None,
                    }
                };
                let instance =
                    instance.unwrap_or_else(|| "(random, made with the first report)".to_owned());
                out[kind.name()] = json!({
                    "enabled": kind.enabled(&config),
                    "request": if config.url.is_empty() {
                        "(no [reporting] url)".to_owned()
                    } else {
                        format!("{} {}", kind.method(), endpoint(&config, kind))
                    },
                    "body": report_body(server, &config, kind, &instance),
                });
            }
            Ok(out)
        }
        "delist" => {
            if config.listing.enabled {
                return Err(
                    "listing is still enabled and would come back with the next report: set [reporting.listing] enabled = false and rehash first"
                        .to_owned(),
                );
            }
            if config.url.is_empty() {
                return Err("[reporting] url is not set".to_owned());
            }
            let identity = {
                let _file = reporting.file.lock();
                stored_identity(Reporting::state_file(&config)?, Kind::Listing)?
            }
            .ok_or_else(|| "this server has no listing identity: it was never listed".to_owned())?;
            let url = endpoint(&config, Kind::Listing);
            send(&config, &identity, "DELETE", &url, b"").await?;
            Ok(json!({"delisted": identity.id()}))
        }
        "reset-id" => {
            let kinds = match args.get(1) {
                None => Kind::ALL.to_vec(),
                Some(name) => vec![Kind::parse(name).ok_or_else(|| usage.to_owned())?],
            };
            let _file = reporting.file.lock();
            let path = Reporting::state_file(&config)?;
            let mut keys = read_keys(path)?;
            let mut removed = Vec::new();
            for kind in kinds {
                if keys.remove(kind.name()).is_some() {
                    removed.push(kind.name());
                }
            }
            if !removed.is_empty() {
                write_keys(path, &keys)?;
            }
            Ok(json!({"removed": removed, "note": "an enabled report makes a new random ID"}))
        }
        _ => Err(usage.to_owned()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_never_repeat() {
        let last = Mutex::new(0);
        assert_eq!(next_timestamp(&last, 1000), 1000);
        assert_eq!(next_timestamp(&last, 1000), 1001);
        assert_eq!(next_timestamp(&last, 1000), 1002);
        assert_eq!(next_timestamp(&last, 1010), 1010);
        // The clock was an hour ahead and is right again.
        assert_eq!(next_timestamp(&last, 5000), 5000);
        assert_eq!(next_timestamp(&last, 1400), 1400);
    }

    #[test]
    fn figures_become_coarse_ranges() {
        let of = |n| count_bucket(n);
        assert_eq!(
            [
                of(0),
                of(1),
                of(9),
                of(10),
                of(199),
                of(200),
                of(4999),
                of(99_999)
            ],
            [
                "0",
                "1-9",
                "1-9",
                "10-49",
                "50-199",
                "200-999",
                "1000-4999",
                "5000+"
            ]
        );
        let day = 86_400;
        assert_eq!(uptime_bucket(day - 1), "<1d");
        assert_eq!(uptime_bucket(day), "1-6d");
        assert_eq!(uptime_bucket(7 * day), "7-29d");
        assert_eq!(uptime_bucket(400 * day), "30d+");
    }

    #[test]
    fn an_identity_is_random_kept_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reporting.json");
        let heartbeat = ensure_identity(&path, Kind::Heartbeat).unwrap().id();
        let listing = ensure_identity(&path, Kind::Listing).unwrap().id();
        assert_eq!(heartbeat.len(), 32);
        assert_ne!(heartbeat, listing, "the two cannot be joined by the ID");
        assert_eq!(
            ensure_identity(&path, Kind::Heartbeat).unwrap().id(),
            heartbeat
        );
        let other = dir.path().join("other.json");
        assert_ne!(
            ensure_identity(&other, Kind::Heartbeat).unwrap().id(),
            heartbeat
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // A damaged file is an error, not a silent new identity.
        std::fs::write(&path, "{").unwrap();
        assert!(ensure_identity(&path, Kind::Heartbeat).is_err());
    }
}
