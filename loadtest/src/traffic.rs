//! `loadtest traffic` — active message load with end-to-end delivery latency.
//!
//! Every client registers and joins a channel; *senders* then post
//! `PRIVMSG #chan :lt <sender> <seq> <micros>` at a fixed rate, where
//! `<micros>` is the send instant on a clock shared by every client of this
//! process. Each receiver computes `now - micros` for every such line: the
//! end-to-end delivery latency through the server.
//!
//! **Accounting.** For each message sent, the generator adds the number of
//! *counted* receivers in that channel (everyone but the sender, and but the
//! reconnecting clients of the replay profile) to the expected deliveries of
//! their group. A receiver that is slow, disconnected or never gets a line
//! still counts as expected: missing deliveries stay in the report as
//! `expected - received`.
//!
//! **Groups.** `normal` receivers read as fast as they can; `slow` receivers
//! (the `slow-receivers` profile) pause after every line, so their SendQ on
//! the server fills up. Latency is reported per group, which shows whether a
//! full SendQ only hurts the affected connection.
//!
//! See `loadtest/README.md` for the profiles and the report format.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::net::{Dialer, Reader, Writer};
use tokio::sync::{Notify, Semaphore};

/// A named load shape; every parameter can still be overridden by a flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    /// Many channels of a few members each: cheap fan-out, many targets.
    SmallChannels,
    /// One channel holding everyone: each message fans out to all clients.
    LargeChannel,
    /// `LargeChannel` plus a few receivers that read slowly.
    SlowReceivers,
    /// Most clients drop and reconnect at once, each replaying history,
    /// while the rest keep chatting.
    ReconnectReplay,
    /// A tiny `SmallChannels` run for CI.
    Ci,
    /// A long, mixed run: small channels with steady traffic, part of every
    /// channel reconnecting and replaying history on a fixed period, with a
    /// time series of the server's resources and latencies.
    Soak,
    /// A fixed, mid-sized mixed run for the CI performance comparison.
    Bench,
}

impl Profile {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "small-channels" => Self::SmallChannels,
            "large-channel" => Self::LargeChannel,
            "slow-receivers" => Self::SlowReceivers,
            "reconnect-replay" => Self::ReconnectReplay,
            "ci" => Self::Ci,
            "soak" => Self::Soak,
            "bench" => Self::Bench,
            _ => return None,
        })
    }

    fn name(self) -> &'static str {
        match self {
            Self::SmallChannels => "small-channels",
            Self::LargeChannel => "large-channel",
            Self::SlowReceivers => "slow-receivers",
            Self::ReconnectReplay => "reconnect-replay",
            Self::Ci => "ci",
            Self::Soak => "soak",
            Self::Bench => "bench",
        }
    }

    /// Whether part of every channel drops and reconnects (with replay).
    fn churns(self) -> bool {
        matches!(self, Self::ReconnectReplay | Self::Soak)
    }
}

/// Load parameters (profile defaults, then flags).
#[derive(Debug, Clone)]
struct Params {
    addr: SocketAddr,
    profile: Profile,
    /// Total clients.
    clients: usize,
    /// Members per channel (`0` = one channel for everyone).
    channel_size: usize,
    /// Senders per channel (the first members of each channel).
    senders_per_channel: usize,
    /// Messages per second per sender.
    rate: f64,
    /// Length of the measured phase.
    duration: Duration,
    /// Slow receivers (`slow-receivers`), spread over the channel.
    slow: usize,
    /// The ids chosen as slow receivers (see [`Params::pick_slow`]).
    slow_ids: std::collections::HashSet<usize>,
    /// Pause a slow receiver takes after every line.
    slow_delay: Duration,
    /// Clients per channel that never reconnect (`reconnect-replay`).
    stable_per_channel: usize,
    /// History lines written per channel before the reconnect storm.
    prefill: usize,
    /// Messages a reconnecting client asks to replay.
    replay_limit: usize,
    /// Loopback source addresses to spread sockets over.
    src_ips: usize,
    /// How long to wait for stragglers after the senders stop.
    drain: Duration,
    server_pid: Option<u32>,
    server_config: Option<PathBuf>,
    commit: Option<String>,
    host_label: Option<String>,
    out: Option<PathBuf>,
    fail_on_loss: bool,
    /// Connect with TLS (to a TLS listener).
    tls: bool,
    /// Repeat the reconnect storm on this period (`soak`); `None` = one
    /// storm a quarter into the run (`reconnect-replay`).
    churn_every: Option<Duration>,
    /// Record a time-series sample on this period.
    sample_every: Option<Duration>,
    /// The server's database, whose size (with its `-wal`) is sampled.
    db: Option<PathBuf>,
}

impl Params {
    /// The `CHATHISTORY` limit actually asked for: the server serves at most
    /// [`CHATHISTORY_MAX`] lines a request.
    fn replay_request(&self) -> usize {
        self.replay_limit.clamp(1, CHATHISTORY_MAX)
    }

    /// The lines one complete replay holds.
    fn replay_expected(&self) -> u64 {
        self.replay_request().min(self.prefill) as u64
    }

    fn defaults(addr: SocketAddr, profile: Profile) -> Self {
        let mut p = Self {
            addr,
            profile,
            clients: 2000,
            channel_size: 10,
            senders_per_channel: 10,
            rate: 0.5,
            duration: Duration::from_secs(30),
            slow: 0,
            slow_ids: std::collections::HashSet::new(),
            slow_delay: Duration::from_millis(50),
            stable_per_channel: 0,
            prefill: 0,
            replay_limit: 100,
            src_ips: 1,
            drain: Duration::from_secs(10),
            server_pid: None,
            server_config: None,
            commit: None,
            host_label: None,
            out: None,
            fail_on_loss: false,
            tls: false,
            churn_every: None,
            sample_every: None,
            db: None,
        };
        match profile {
            Profile::SmallChannels => {}
            Profile::LargeChannel => {
                p.clients = 1000;
                p.channel_size = 0;
                p.senders_per_channel = 20;
                p.rate = 2.0;
            }
            Profile::SlowReceivers => {
                p.clients = 1000;
                p.channel_size = 0;
                p.senders_per_channel = 20;
                p.rate = 2.0;
                p.slow = 10;
            }
            Profile::ReconnectReplay => {
                p.clients = 1000;
                p.channel_size = 50;
                p.senders_per_channel = 2;
                p.rate = 2.0;
                p.stable_per_channel = 5;
                p.prefill = 100;
            }
            Profile::Ci => {
                p.clients = 60;
                p.channel_size = 6;
                p.senders_per_channel = 6;
                p.rate = 2.0;
                p.duration = Duration::from_secs(5);
                p.drain = Duration::from_secs(5);
            }
            Profile::Soak => {
                p.clients = 400;
                p.channel_size = 20;
                p.senders_per_channel = 2;
                p.rate = 1.0;
                p.stable_per_channel = 10;
                p.prefill = 50;
                p.replay_limit = 50;
                p.duration = Duration::from_secs(3600);
                p.churn_every = Some(Duration::from_secs(300));
                p.sample_every = Some(Duration::from_secs(60));
            }
            Profile::Bench => {
                p.clients = 300;
                p.channel_size = 0;
                p.senders_per_channel = 10;
                p.rate = 4.0;
                p.duration = Duration::from_secs(20);
                p.drain = Duration::from_secs(5);
            }
        }
        p.pick_slow();
        p
    }

    /// Choose exactly `slow` slow receivers, spread evenly over the clients
    /// that may be one (never a sender, never a churning client). `false`
    /// when there are not enough such clients.
    fn pick_slow(&mut self) -> bool {
        let eligible: Vec<usize> = (0..self.clients)
            .filter(|&id| {
                let slot = self.slot(id);
                slot >= self.senders_per_channel
                    && !(self.profile.churns() && slot >= self.stable_per_channel)
            })
            .collect();
        self.slow_ids.clear();
        if self.slow > eligible.len() {
            return false;
        }
        if let Some(stride) = eligible.len().checked_div(self.slow) {
            for i in 0..self.slow {
                if let Some(&id) = eligible.get(i * stride + stride - 1) {
                    self.slow_ids.insert(id);
                }
            }
        }
        true
    }

    fn channels(&self) -> usize {
        if self.channel_size == 0 {
            1
        } else {
            self.clients.div_ceil(self.channel_size)
        }
    }

    fn channel_of(&self, id: usize) -> usize {
        id.checked_div(self.channel_size).unwrap_or(0)
    }

    /// Position within the channel.
    fn slot(&self, id: usize) -> usize {
        if self.channel_size == 0 {
            id
        } else {
            id % self.channel_size
        }
    }

    fn role(&self, id: usize) -> Role {
        let slot = self.slot(id);
        if self.profile.churns() && slot >= self.stable_per_channel {
            return Role::Churn;
        }
        if self.slow_ids.contains(&id) {
            return Role::Slow;
        }
        Role::Normal
    }

    fn is_sender(&self, id: usize) -> bool {
        self.slot(id) < self.senders_per_channel && self.role(id) == Role::Normal
    }

    fn json(&self) -> Value {
        json!({
            "profile": self.profile.name(),
            "target": self.addr.to_string(),
            "clients": self.clients,
            "channels": self.channels(),
            "channel_size": if self.channel_size == 0 { self.clients } else { self.channel_size },
            "senders_per_channel": self.senders_per_channel,
            "rate_per_sender": self.rate,
            "duration_secs": self.duration.as_secs_f64(),
            "slow_receivers": self.slow,
            "slow_delay_ms": self.slow_delay.as_millis() as u64,
            "stable_per_channel": self.stable_per_channel,
            "prefill_per_channel": self.prefill,
            "replay_limit": self.replay_limit,
            "source_ips": self.src_ips,
            "drain_secs": self.drain.as_secs_f64(),
            "tls": self.tls,
            "churn_every_secs": self.churn_every.map(|d| d.as_secs_f64()),
            "sample_every_secs": self.sample_every.map(|d| d.as_secs_f64()),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// Counted receiver that reads at full speed.
    Normal,
    /// Counted receiver that pauses after every line.
    Slow,
    /// Reconnects in the storm; replays history; not counted for live lines.
    Churn,
}

/// Counters per receiver group (`normal`, `slow`).
#[derive(Debug, Default)]
struct Group {
    expected: AtomicU64,
    received: AtomicU64,
    disconnects: AtomicU64,
    /// Every latency of the run, bucketed: a soak runs for days.
    samples: Mutex<Histogram>,
    /// Latencies since the last time-series sample (only with sampling on).
    window: Mutex<Vec<u32>>,
}

#[derive(Debug, Default)]
struct Replay {
    millis: Vec<u32>,
    lines: u64,
    expected_lines: u64,
    failed: u64,
    /// Replays that completed with fewer history lines than requested and
    /// stored (a truncated or empty batch).
    short: u64,
    /// Replay attempts begun (each ends in `millis` or `failed`).
    started: u64,
    /// The report is being assembled: an attempt still running then has
    /// already been counted as failed, and records nothing more.
    closed: bool,
}

impl Replay {
    fn finished(&self) -> u64 {
        self.millis.len() as u64 + self.failed
    }
}

#[derive(Debug)]
struct Shared {
    origin: Instant,
    sending: AtomicBool,
    stopping: AtomicBool,
    sent: AtomicU64,
    normal: Group,
    slow: Group,
    churn_disconnects: AtomicU64,
    /// Counted (normal, slow) receivers per channel that finished setup.
    members: Mutex<Vec<(u64, u64)>>,
    /// The first few setup errors, for the report.
    setup_errors: Mutex<Vec<String>>,
    storm: Notify,
    replay: Mutex<Replay>,
    /// Per-run nick prefix, so a run never collides with the lingering
    /// sessions of the previous one.
    run: String,
    server_version: Mutex<Option<String>>,
    dialer: Dialer,
    /// Whether receivers also feed the time-series window.
    windowed: bool,
    /// Reconnect storms so far (each reconnect uses a fresh nick).
    storms: AtomicU64,
    /// The time series (`--sample-every`).
    series: Mutex<Vec<Value>>,
}

impl Shared {
    fn group(&self, role: Role) -> Option<&Group> {
        match role {
            Role::Normal => Some(&self.normal),
            Role::Slow => Some(&self.slow),
            Role::Churn => None,
        }
    }

    fn micros(&self) -> u64 {
        self.origin.elapsed().as_micros() as u64
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: loadtest traffic <host:port> --profile <small-channels|large-channel|slow-receivers|reconnect-replay|soak|bench|ci>\n\
         \x20   [--clients N] [--channel-size N (0 = one channel)] [--senders N] [--rate MSG/S]\n\
         \x20   [--duration SECS] [--slow N] [--slow-delay-ms MS] [--stable N] [--prefill N]\n\
         \x20   [--replay-limit N] [--src-ips N] [--drain SECS] [--server-pid PID]\n\
         \x20   [--server-config PATH] [--commit SHA] [--host-label TEXT] [--out report.json]\n\
         \x20   [--fail-on-loss] [--tls] [--churn-every SECS] [--sample-every SECS] [--db PATH]"
    );
    std::process::exit(64);
}

fn parse_args(args: &[String]) -> Params {
    let Some(addr) = args.first().and_then(|a| a.parse().ok()) else {
        usage()
    };
    let profile = args
        .iter()
        .position(|a| a == "--profile")
        .and_then(|i| args.get(i + 1))
        .and_then(|p| Profile::parse(p))
        .unwrap_or_else(|| usage());
    let mut p = Params::defaults(addr, profile);
    let mut iter = args[1..].iter();
    while let Some(flag) = iter.next() {
        let mut value = || iter.next().cloned().unwrap_or_else(|| usage());
        macro_rules! num {
            () => {
                value().parse().unwrap_or_else(|_| usage())
            };
        }
        match flag.as_str() {
            "--profile" => {
                value();
            }
            "--clients" => p.clients = num!(),
            "--channel-size" => p.channel_size = num!(),
            "--senders" => p.senders_per_channel = num!(),
            "--rate" => p.rate = num!(),
            "--duration" => p.duration = Duration::from_secs_f64(num!()),
            "--slow" => p.slow = num!(),
            "--slow-delay-ms" => p.slow_delay = Duration::from_millis(num!()),
            "--stable" => p.stable_per_channel = num!(),
            "--prefill" => p.prefill = num!(),
            "--replay-limit" => p.replay_limit = num!(),
            "--src-ips" => p.src_ips = num!(),
            "--drain" => p.drain = Duration::from_secs_f64(num!()),
            "--server-pid" => p.server_pid = Some(num!()),
            "--server-config" => p.server_config = Some(PathBuf::from(value())),
            "--commit" => p.commit = Some(value()),
            "--host-label" => p.host_label = Some(value()),
            "--out" => p.out = Some(PathBuf::from(value())),
            "--fail-on-loss" => p.fail_on_loss = true,
            "--tls" => p.tls = true,
            "--churn-every" => p.churn_every = Some(Duration::from_secs_f64(num!())),
            "--sample-every" => p.sample_every = Some(Duration::from_secs_f64(num!())),
            "--db" => p.db = Some(PathBuf::from(value())),
            _ => usage(),
        }
    }
    p.src_ips = p.src_ips.max(1);
    for period in [p.churn_every, p.sample_every].into_iter().flatten() {
        if period.is_zero() {
            eprintln!("--churn-every and --sample-every must be positive");
            usage();
        }
    }
    p.clients = p.clients.max(2);
    // A rate must give every sender a finite, non-zero send period.
    if !(p.rate.is_finite() && p.rate > 0.0) || !(1.0 / p.rate).is_finite() || 1.0 / p.rate < 1e-6 {
        eprintln!("--rate must be a positive number of messages per second (at most 1000000)");
        usage();
    }
    if !p.pick_slow() {
        eprintln!(
            "--slow {} needs that many clients that are neither senders nor churning",
            p.slow
        );
        usage();
    }
    p
}

/// Run `loadtest traffic …`; returns the process exit code.
pub async fn run(args: &[String]) -> i32 {
    let params = Arc::new(parse_args(args));
    let shared = Arc::new(Shared {
        origin: Instant::now(),
        sending: AtomicBool::new(false),
        stopping: AtomicBool::new(false),
        sent: AtomicU64::new(0),
        normal: Group::default(),
        slow: Group::default(),
        churn_disconnects: AtomicU64::new(0),
        members: Mutex::new(vec![(0, 0); params.channels()]),
        setup_errors: Mutex::new(Vec::new()),
        storm: Notify::new(),
        replay: Mutex::new(Replay::default()),
        run: format!(
            "{:x}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis() % 0xfffff)
        ),
        server_version: Mutex::new(None),
        dialer: Dialer::new(params.tls),
        windowed: params.sample_every.is_some(),
        storms: AtomicU64::new(0),
        series: Mutex::new(Vec::new()),
    });
    let rss_before = params.server_pid.and_then(rss_kib);
    let db_before = params.db.as_deref().map(db_bytes);
    eprintln!(
        "traffic: profile {} — {} clients in {} channel(s) against {}",
        params.profile.name(),
        params.clients,
        params.channels(),
        params.addr
    );

    // 1. Connect, register and join everyone before any load starts.
    let gate = Arc::new(Semaphore::new(2000));
    let mut connecting = Vec::with_capacity(params.clients);
    for id in 0..params.clients {
        let gate = gate.clone();
        let params = params.clone();
        let shared = shared.clone();
        connecting.push(tokio::spawn(async move {
            let _permit = gate.acquire_owned().await.ok()?;
            let nick = format!("t{}x{id}", shared.run);
            match join(&params, &shared, id, &nick, false).await {
                Ok(conn) => Some(conn),
                Err(err) => {
                    let mut errors = shared
                        .setup_errors
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if errors.len() < 5 {
                        errors.push(format!("client {id}: {err}"));
                    }
                    None
                }
            }
        }));
    }
    let mut conns = Vec::with_capacity(params.clients);
    let mut setup_failed = 0u64;
    for (id, handle) in connecting.into_iter().enumerate() {
        match handle.await.ok().flatten() {
            Some((reader, writer)) => conns.push(Some((id, reader, writer))),
            None => {
                setup_failed += 1;
                conns.push(None);
            }
        }
    }
    eprintln!(
        "traffic: {} connected, {setup_failed} failed to set up",
        params.clients as u64 - setup_failed
    );
    // Expected deliveries count the receivers that are actually in place;
    // setup failures are reported on their own.
    {
        let mut members = shared.members.lock().unwrap_or_else(|e| e.into_inner());
        for (id, _, _) in conns.iter().flatten() {
            let entry = &mut members[params.channel_of(*id)];
            match params.role(*id) {
                Role::Normal => entry.0 += 1,
                Role::Slow => entry.1 += 1,
                Role::Churn => {}
            }
        }
    }

    // 2. Readers (and, for senders, writers) per client.
    let mut tasks = Vec::new();
    let mut writers: HashMap<usize, Arc<tokio::sync::Mutex<Writer>>> = HashMap::new();
    for (id, reader, writer) in conns.into_iter().flatten() {
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let role = params.role(id);
        if params.is_sender(id) {
            writers.insert(id, writer.clone());
        }
        let (p, s) = (params.clone(), shared.clone());
        tasks.push(tokio::spawn(async move {
            if role == Role::Churn {
                churn(p, s, id, reader, writer).await;
            } else {
                receive(s, role, reader, writer, p.slow_delay).await;
            }
        }));
    }

    // 3. History to replay (reconnect-replay only).
    if params.prefill > 0 {
        prefill(&params, &writers).await;
    }

    // 4. The measured phase.
    let sampler = ResourceSampler::start(params.server_pid);
    shared.sending.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let deadline = tokio::time::Instant::now() + params.duration;
    let mut senders = Vec::new();
    for (&id, writer) in &writers {
        let (p, s, w) = (params.clone(), shared.clone(), writer.clone());
        senders.push(tokio::spawn(send_loop(p, s, id, w, deadline)));
    }
    let series = params.sample_every.map(|every| {
        let (p, s) = (params.clone(), shared.clone());
        tokio::spawn(time_series(p, s, every, started))
    });
    if params.profile.churns() {
        match params.churn_every {
            None => {
                tokio::time::sleep(params.duration / 4).await;
                eprintln!("traffic: reconnect storm");
                shared.storms.fetch_add(1, Ordering::SeqCst);
                shared.storm.notify_waiters();
            }
            Some(every) => {
                let mut next = started + every;
                while next + every / 2 < started + params.duration {
                    tokio::time::sleep(next.saturating_duration_since(Instant::now())).await;
                    let n = shared.storms.fetch_add(1, Ordering::SeqCst) + 1;
                    eprintln!("traffic: reconnect storm {n}");
                    shared.storm.notify_waiters();
                    next += every;
                }
            }
        }
    }
    let remaining = params.duration.saturating_sub(started.elapsed());
    tokio::time::sleep(remaining).await;
    shared.sending.store(false, Ordering::SeqCst);
    let timeseries = match series {
        Some(task) => {
            task.abort();
            let _ = task.await;
            std::mem::take(&mut *shared.series.lock().unwrap_or_else(|e| e.into_inner()))
        }
        None => Vec::new(),
    };
    let mut senders_failed = 0u64;
    for sender in senders {
        if sender.await.is_err() {
            senders_failed += 1;
        }
    }
    let measured = started.elapsed();
    // CPU and memory cover the measured phase only, the same interval the
    // averages divide by.
    let resources = sampler.finish(measured);
    if senders_failed > 0 {
        eprintln!("traffic: {senders_failed} sender task(s) failed");
    }
    let setup_failed = setup_failed + senders_failed;

    // 5. Let stragglers arrive, then stop.
    let drain_until = Instant::now() + params.drain;
    while Instant::now() < drain_until {
        let normal_done = shared.normal.received.load(Ordering::SeqCst)
            >= shared.normal.expected.load(Ordering::SeqCst);
        let slow_done = shared.slow.received.load(Ordering::SeqCst)
            >= shared.slow.expected.load(Ordering::SeqCst);
        // Replays still running are waited for too (within the budget).
        let replays_done = {
            let replay = shared.replay.lock().unwrap_or_else(|e| e.into_inner());
            replay.finished() >= replay.started
        };
        if normal_done && slow_done && replays_done {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    shared.stopping.store(true, Ordering::SeqCst);
    for task in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
    // The senders' write halves: with the readers gone, dropping them
    // closes the last connections before the after-run sample below.
    drop(writers);
    {
        // A replay still unfinished now failed: it must not vanish from
        // the report (a detached task records nothing after this).
        let mut replay = shared.replay.lock().unwrap_or_else(|e| e.into_inner());
        let unfinished = replay.started.saturating_sub(replay.finished());
        replay.failed += unfinished;
        replay.expected_lines += unfinished * params.replay_expected();
        replay.closed = true;
    }

    // Every client is gone now: what the server holds afterwards, against
    // what it held before the first client connected, shows retained state.
    let (rss_after, db_after) = if params.server_pid.is_some() || params.db.is_some() {
        tokio::time::sleep(Duration::from_secs(3)).await;
        (
            params.server_pid.and_then(rss_kib),
            params.db.as_deref().map(db_bytes),
        )
    } else {
        (None, None)
    };
    let mut report = report(&params, &shared, setup_failed, measured, resources);
    report["before_after"] = json!({
        "server_rss_before_kib": rss_before,
        "server_rss_after_kib": rss_after,
        "db_bytes_before": db_before,
        "db_bytes_after": db_after,
        "note": "before = before the first client connected; after = 3 s after the last one was told to stop",
    });
    report["storms"] = json!(shared.storms.load(Ordering::SeqCst));
    report["timeseries"] = json!(timeseries);
    print_summary(&report);
    if let Some(path) = &params.out {
        let text = serde_json::to_string_pretty(&report).unwrap_or_default();
        if let Err(err) = std::fs::write(path, text) {
            eprintln!("traffic: writing {}: {err}", path.display());
            return 1;
        }
        eprintln!("traffic: report written to {}", path.display());
    }
    let missing = report["deliveries"]["normal"]["missing"]
        .as_u64()
        .unwrap_or(0);
    if params.fail_on_loss && (missing > 0 || setup_failed > 0) {
        eprintln!("traffic: FAILED — {missing} normal delivery(ies) missing, {setup_failed} setup failure(s)");
        return 2;
    }
    0
}

/// Connect, register as `nick` and join the client's channel; with `replay`,
/// negotiate history capabilities first.
async fn join(
    params: &Params,
    shared: &Shared,
    id: usize,
    nick: &str,
    replay: bool,
) -> std::io::Result<(Reader, Writer)> {
    let (mut reader, mut wr, _) = shared
        .dialer
        .connect(params.addr, crate::net::source(id, params.src_ips))
        .await?;
    let caps = if replay {
        "CAP REQ :batch draft/chathistory server-time message-tags\r\n"
    } else {
        ""
    };
    let end = if replay { "CAP END\r\n" } else { "" };
    crate::net::send(
        &mut wr,
        format!("{caps}NICK {nick}\r\nUSER {nick} 0 * :load\r\n{end}").as_bytes(),
    )
    .await?;
    let channel = params.channel_of(id);
    let mut line = String::new();
    let mut joined = false;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        line.clear();
        let left = deadline.saturating_duration_since(Instant::now());
        let n = tokio::time::timeout(left, reader.read_line(&mut line))
            .await
            .map_err(|_| std::io::Error::other("setup timed out"))??;
        if n == 0 {
            return Err(std::io::Error::other("closed during setup"));
        }
        if let Some(token) = line.strip_prefix("PING ") {
            crate::net::send(&mut wr, format!("PONG {token}").as_bytes()).await?;
        } else if word(&line, 1) == Some("004") {
            let mut version = shared
                .server_version
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if version.is_none() {
                *version = word(&line, 4).map(str::to_owned);
            }
        } else if word(&line, 1) == Some("001") && !joined {
            joined = true;
            crate::net::send(&mut wr, format!("JOIN #lt{channel}\r\n").as_bytes()).await?;
        } else if word(&line, 1) == Some("366") {
            return Ok((reader, wr));
        } else if matches!(
            word(&line, 1),
            Some("432" | "433" | "471" | "473" | "474" | "475")
        ) || line.starts_with("ERROR")
        {
            return Err(std::io::Error::other(line.trim().to_owned()));
        }
    }
}

/// The `n`th space-separated word of a line without tags.
pub(crate) fn word(line: &str, n: usize) -> Option<&str> {
    let line = if line.starts_with('@') {
        line.split_once(' ').map_or("", |(_, rest)| rest)
    } else {
        line
    };
    line.split_ascii_whitespace().nth(n)
}

/// Parse a load line `… PRIVMSG #ltN :lt <sender> <seq> <micros>`.
fn load_stamp(line: &str) -> Option<u64> {
    let (_, body) = line.split_once(" :lt ")?;
    body.split_ascii_whitespace().nth(2)?.parse().ok()
}

/// What one bounded read produced.
enum Polled {
    /// A complete line (with its line ending).
    Line(String),
    /// Nothing complete within the poll interval; keep polling.
    Idle,
    /// The connection is gone.
    Closed,
}

/// Read the next line, waiting at most 200 ms so callers can check for the
/// end of the run. Unlike `read_line`, a poll that times out mid-line keeps
/// the bytes read so far in `partial` (`read_until` appends in place), so no
/// line is ever torn or lost.
async fn poll_line(reader: &mut Reader, partial: &mut Vec<u8>) -> Polled {
    match tokio::time::timeout(
        Duration::from_millis(200),
        reader.read_until(b'\n', partial),
    )
    .await
    {
        Err(_) => Polled::Idle,
        Ok(Ok(0) | Err(_)) => Polled::Closed,
        Ok(Ok(_)) => {
            let line = String::from_utf8_lossy(partial).into_owned();
            partial.clear();
            Polled::Line(line)
        }
    }
}

/// A counted receiver: read everything, time load lines, answer PINGs.
async fn receive(
    shared: Arc<Shared>,
    role: Role,
    mut reader: Reader,
    writer: Arc<tokio::sync::Mutex<Writer>>,
    slow_delay: Duration,
) {
    let Some(group) = shared.group(role) else {
        return;
    };
    let mut samples = Histogram::default();
    let mut partial = Vec::new();
    loop {
        if shared.stopping.load(Ordering::SeqCst) {
            break;
        }
        let line = match poll_line(&mut reader, &mut partial).await {
            Polled::Idle => continue,
            Polled::Closed => {
                if !shared.stopping.load(Ordering::SeqCst) {
                    group.disconnects.fetch_add(1, Ordering::SeqCst);
                }
                break;
            }
            Polled::Line(line) => line,
        };
        if let Some(token) = line.strip_prefix("PING ") {
            pong(&writer, token).await;
            continue;
        }
        if let Some(sent) = load_stamp(&line) {
            let latency = shared.micros().saturating_sub(sent);
            let latency = u32::try_from(latency).unwrap_or(u32::MAX);
            samples.record(latency);
            // The time series reports normal receivers only; a slow
            // receiver's window would never be drained.
            if shared.windowed && role == Role::Normal {
                group
                    .window
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(latency);
            }
            group.received.fetch_add(1, Ordering::SeqCst);
        }
        if role == Role::Slow {
            tokio::time::sleep(slow_delay).await;
        }
    }
    group
        .samples
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .merge(&samples);
}

/// A reconnecting client (`reconnect-replay`, `soak`): idle-read until a
/// storm, then drop the connection, reconnect, replay the channel's history
/// and time it, then idle-read until the end — or, with `--churn-every`,
/// until the next storm, and again.
async fn churn(
    params: Arc<Params>,
    shared: Arc<Shared>,
    id: usize,
    reader: Reader,
    writer: Arc<tokio::sync::Mutex<Writer>>,
) {
    let mut conn = Some((reader, writer));
    loop {
        let storm = shared.storm.notified();
        tokio::pin!(storm);
        match conn.take() {
            Some((reader, writer)) => {
                idle(&shared, reader, writer, Some(storm.as_mut())).await;
            }
            // The last replay failed: no connection, wait for the next storm.
            None => loop {
                if shared.stopping.load(Ordering::SeqCst) {
                    return;
                }
                tokio::select! {
                    () = storm.as_mut() => break,
                    () = tokio::time::sleep(Duration::from_millis(200)) => {}
                }
            },
        }
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        conn = replay_once(&params, &shared, id).await;
        if params.churn_every.is_none() {
            if let Some((reader, writer)) = conn {
                idle(&shared, reader, writer, None).await;
            }
            return;
        }
    }
}

/// Reconnect and replay once, recording the attempt; the connection on
/// success.
async fn replay_once(
    params: &Params,
    shared: &Shared,
    id: usize,
) -> Option<(Reader, Arc<tokio::sync::Mutex<Writer>>)> {
    let started = Instant::now();
    let expected_lines = params.replay_expected();
    shared
        .replay
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .started += 1;
    let storm = shared.storms.load(Ordering::SeqCst);
    let outcome = async {
        let nick = format!("r{}x{id}s{storm}", shared.run);
        let (mut reader, mut wr) = join(params, shared, id, &nick, true).await?;
        crate::net::send(
            &mut wr,
            format!(
                "CHATHISTORY LATEST #lt{} * {}\r\n",
                params.channel_of(id),
                params.replay_request()
            )
            .as_bytes(),
        )
        .await?;
        let mut lines = 0u64;
        let mut line = String::new();
        // The history batch's reference: live lines (stable clients keep
        // sending) can arrive between its boundaries and must not count.
        let mut batch: Option<String> = None;
        loop {
            line.clear();
            let n = tokio::time::timeout(Duration::from_secs(30), reader.read_line(&mut line))
                .await
                .map_err(|_| std::io::Error::other("replay timed out"))??;
            if n == 0 {
                return Err(std::io::Error::other("closed during replay"));
            }
            if let Some(reference) = batch_opened(&line, "chathistory") {
                batch = Some(reference.to_owned());
            } else if let Some(reference) = batch.as_deref() {
                if batch_closed(&line) == Some(reference) {
                    break;
                }
                if line.contains(" PRIVMSG ") && batch_tag(&line) == Some(reference) {
                    lines += 1;
                }
            } else if line.contains("FAIL CHATHISTORY") {
                return Err(std::io::Error::other(line.trim().to_owned()));
            }
        }
        Ok::<_, std::io::Error>((lines, reader, wr))
    }
    .await;
    let millis = u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX);
    let mut replay = shared.replay.lock().unwrap_or_else(|e| e.into_inner());
    if replay.closed {
        return None;
    }
    replay.expected_lines += expected_lines;
    match outcome {
        Ok((lines, reader, wr)) => {
            replay.millis.push(millis);
            replay.lines += lines;
            if lines < expected_lines {
                replay.short += 1;
            }
            Some((reader, Arc::new(tokio::sync::Mutex::new(wr))))
        }
        Err(_) => {
            replay.failed += 1;
            None
        }
    }
}

/// Read and discard (answering PINGs) until the run stops — or until `until`
/// fires, in which case the connection is dropped.
async fn idle(
    shared: &Shared,
    mut reader: Reader,
    writer: Arc<tokio::sync::Mutex<Writer>>,
    mut until: Option<std::pin::Pin<&mut tokio::sync::futures::Notified<'_>>>,
) {
    let mut partial = Vec::new();
    loop {
        if shared.stopping.load(Ordering::SeqCst) {
            return;
        }
        let read = poll_line(&mut reader, &mut partial);
        let result = match until.as_mut() {
            Some(signal) => tokio::select! {
                () = signal.as_mut() => {
                    let _ = crate::net::send(&mut *writer.lock().await, b"QUIT :reconnect storm\r\n").await;
                    return;
                }
                r = read => r,
            },
            None => read.await,
        };
        match result {
            Polled::Idle => continue,
            Polled::Closed => {
                if !shared.stopping.load(Ordering::SeqCst) {
                    shared.churn_disconnects.fetch_add(1, Ordering::SeqCst);
                }
                return;
            }
            Polled::Line(line) => {
                if let Some(token) = line.strip_prefix("PING ") {
                    pong(&writer, token).await;
                }
            }
        }
    }
}

/// The reference of a `BATCH +<ref> <kind>` line of this kind.
fn batch_opened<'a>(line: &'a str, kind: &str) -> Option<&'a str> {
    let rest = &line[line.find(" BATCH +")? + 8..];
    let mut words = rest.split_whitespace();
    let reference = words.next()?;
    (words.next() == Some(kind)).then_some(reference)
}

/// The reference of a `BATCH -<ref>` line.
fn batch_closed(line: &str) -> Option<&str> {
    let rest = &line[line.find(" BATCH -")? + 8..];
    rest.split_whitespace().next()
}

/// The `batch` tag of a line.
fn batch_tag(line: &str) -> Option<&str> {
    let tags = line.strip_prefix('@')?.split(' ').next()?;
    tags.split(';').find_map(|tag| tag.strip_prefix("batch="))
}

/// Answer a `PING`. The write is bounded: a server that stops reading must
/// not let it hold the connection's writer (which a sender then waits for)
/// past the run.
async fn pong(writer: &tokio::sync::Mutex<Writer>, token: &str) {
    let line = format!("PONG {token}");
    let deadline = tokio::time::Instant::now() + PONG_TIMEOUT;
    let _ = write_line(writer, line.as_bytes(), deadline).await;
}

/// The most lines a server answers one `CHATHISTORY` request with
/// (`CHATHISTORY=100`).
const CHATHISTORY_MAX: usize = 100;

/// How long a `PONG` may take to write.
const PONG_TIMEOUT: Duration = Duration::from_secs(5);

/// How a bounded write ended.
#[derive(Debug, PartialEq, Eq)]
enum Wrote {
    Done,
    /// The connection is unusable (an I/O error, or shut down by a write
    /// cut off before).
    Failed,
    /// The deadline passed. If the line was cut off mid-way, the writing
    /// side has been shut down.
    TimedOut,
}

/// The writing side of a connection a cut-off write left unusable: every
/// write fails, so no line can follow the fragment.
struct Severed;

impl tokio::io::AsyncWrite for Severed {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
        _: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
    }
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// How long a cut-off write's shutdown may take (TLS sends close_notify,
/// which a peer that does not read can hold up).
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

/// Write one line by `deadline`, flushed (TLS may buffer encrypted bytes
/// after `write_all` returns). Waiting for the writer and writing are
/// bounded separately: a write cut off may leave a partial line, so while
/// the guard is still held the connection is shut down (within
/// [`SHUTDOWN_GRACE`]) and its writer replaced by one that always fails,
/// and no other task can append a line to the fragment.
async fn write_line(
    writer: &tokio::sync::Mutex<Writer>,
    line: &[u8],
    deadline: tokio::time::Instant,
) -> Wrote {
    let Ok(mut wr) = tokio::time::timeout_at(deadline, writer.lock()).await else {
        // Nothing written: the connection is still whole.
        return Wrote::TimedOut;
    };
    let write = async {
        wr.write_all(line).await?;
        wr.flush().await
    };
    match tokio::time::timeout_at(deadline, write).await {
        Ok(Ok(())) => Wrote::Done,
        Ok(Err(_)) => Wrote::Failed,
        Err(_) => {
            let _ = tokio::time::timeout(SHUTDOWN_GRACE, wr.shutdown()).await;
            *wr = Box::new(Severed);
            Wrote::TimedOut
        }
    }
}

/// Write `prefill` history lines per channel (not measured), spread over the
/// channel's senders and kept under the server's per-client flood limit.
async fn prefill(params: &Params, writers: &HashMap<usize, Arc<tokio::sync::Mutex<Writer>>>) {
    eprintln!(
        "traffic: writing {} history line(s) per channel",
        params.prefill
    );
    // Split each channel's history over the writers actually in it (with
    // `--stable 1` a channel may have fewer than `--senders`).
    let mut per_channel: HashMap<usize, usize> = HashMap::new();
    for &id in writers.keys() {
        *per_channel.entry(params.channel_of(id)).or_default() += 1;
    }
    let mut jobs = Vec::new();
    for (&id, writer) in writers {
        let channel = params.channel_of(id);
        let per_sender = params
            .prefill
            .div_ceil(per_channel.get(&channel).copied().unwrap_or(1).max(1));
        let writer = writer.clone();
        jobs.push(tokio::spawn(async move {
            for seq in 0..per_sender {
                let line = format!("PRIVMSG #lt{channel} :history {id} {seq}\r\n");
                if crate::net::send(&mut *writer.lock().await, line.as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
                // Stay below the default 10 lines/s receive rate.
                tokio::time::sleep(Duration::from_millis(125)).await;
            }
        }));
    }
    for job in jobs {
        let _ = job.await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
}

/// One sender: post a timed load line every `1 / rate` seconds.
async fn send_loop(
    params: Arc<Params>,
    shared: Arc<Shared>,
    id: usize,
    writer: Arc<tokio::sync::Mutex<Writer>>,
    deadline: tokio::time::Instant,
) {
    let channel = params.channel_of(id);
    let (normal, slow) = shared.members.lock().unwrap_or_else(|e| e.into_inner())[channel];
    // The sender is a normal member and receives no copy of its own line.
    let expected_normal = normal.saturating_sub(1);
    let period = Duration::from_secs_f64(1.0 / params.rate);
    // Spread the senders' phases over one period.
    let offset = period.mul_f64((id % 97) as f64 / 97.0);
    // Every wait ends at the measured deadline: with a slow rate the next
    // tick may lie far beyond it, and the run must not wait for it.
    if tokio::time::timeout_at(deadline, tokio::time::sleep(offset))
        .await
        .is_err()
    {
        return;
    }
    let mut ticker = tokio::time::interval(period);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut seq = 0u64;
    while shared.sending.load(Ordering::SeqCst) {
        if tokio::time::timeout_at(deadline, ticker.tick())
            .await
            .is_err()
        {
            break;
        }
        if !shared.sending.load(Ordering::SeqCst) {
            break;
        }
        let line = format!(
            "PRIVMSG #lt{channel} :lt {id} {seq} {}\r\n",
            shared.micros()
        );
        // Count before writing: a line that fails to send was still meant to
        // be delivered, so it shows up as missing rather than vanishing.
        shared.sent.fetch_add(1, Ordering::SeqCst);
        shared
            .normal
            .expected
            .fetch_add(expected_normal, Ordering::SeqCst);
        shared.slow.expected.fetch_add(slow, Ordering::SeqCst);
        // The write ends at the deadline too: a server that stops reading
        // fills the socket buffer, and the run must still report.
        if write_line(&writer, line.as_bytes(), deadline).await != Wrote::Done {
            break;
        }
        seq += 1;
    }
}

/// Record one time-series sample every `every` until aborted: the server's
/// RSS and CPU over the interval, the database size, traffic counters and
/// the latency percentiles of the deliveries in the interval.
async fn time_series(params: Arc<Params>, shared: Arc<Shared>, every: Duration, started: Instant) {
    let mut last_cpu = params.server_pid.and_then(cpu_secs);
    let mut last_at = Instant::now();
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    loop {
        ticker.tick().await;
        let now = Instant::now();
        let cpu = params.server_pid.and_then(cpu_secs);
        let cores = match (last_cpu, cpu) {
            (Some(a), Some(b)) => {
                Some((b - a) / now.duration_since(last_at).as_secs_f64().max(0.001))
            }
            _ => None,
        };
        last_cpu = cpu;
        last_at = now;
        let window = |group: &Group| {
            let mut samples =
                std::mem::take(&mut *group.window.lock().unwrap_or_else(|e| e.into_inner()));
            percentiles(&mut samples)
        };
        let replay = {
            let r = shared.replay.lock().unwrap_or_else(|e| e.into_inner());
            json!({"done": r.millis.len(), "failed": r.failed})
        };
        let sample = json!({
            "t_secs": now.duration_since(started).as_secs_f64().round(),
            "server_rss_kib": params.server_pid.and_then(rss_kib),
            "server_cpu_cores": cores,
            "db_bytes": params.db.as_deref().map(db_bytes),
            "sent": shared.sent.load(Ordering::SeqCst),
            "normal_expected": shared.normal.expected.load(Ordering::SeqCst),
            "normal_received": shared.normal.received.load(Ordering::SeqCst),
            "normal_disconnects": shared.normal.disconnects.load(Ordering::SeqCst),
            "latency_normal": window(&shared.normal),
            "replays": replay,
            "storms": shared.storms.load(Ordering::SeqCst),
        });
        eprintln!("traffic: sample {sample}");
        shared
            .series
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(sample);
    }
}

/// The on-disk size of a SQLite database: the file plus its `-wal` and `-shm`.
fn db_bytes(path: &std::path::Path) -> u64 {
    let size = |suffix: &str| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        std::fs::metadata(std::path::Path::new(&name)).map_or(0, |m| m.len())
    };
    size("") + size("-wal") + size("-shm")
}

// ---------------------------------------------------------------------------
// Server resources (Linux /proc)
// ---------------------------------------------------------------------------

struct ResourceSampler {
    pid: Option<u32>,
    cpu_start: Option<f64>,
    peak_rss: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl ResourceSampler {
    fn start(pid: Option<u32>) -> Self {
        let peak_rss = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let task = pid.map(|pid| {
            let (peak, stop) = (peak_rss.clone(), stop.clone());
            tokio::spawn(async move {
                while !stop.load(Ordering::SeqCst) {
                    if let Some(rss) = rss_kib(pid) {
                        peak.fetch_max(rss, Ordering::SeqCst);
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
            })
        });
        Self {
            pid,
            cpu_start: pid.and_then(cpu_secs),
            peak_rss,
            stop,
            task,
        }
    }

    fn finish(mut self, measured: Duration) -> Value {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let Some(pid) = self.pid else {
            return json!({"available": false, "note": "pass --server-pid to sample the server's RSS and CPU"});
        };
        let rss_end = rss_kib(pid);
        let cpu = match (self.cpu_start, cpu_secs(pid)) {
            (Some(a), Some(b)) => Some(b - a),
            _ => None,
        };
        json!({
            "available": rss_end.is_some(),
            "pid": pid,
            "rss_peak_kib": self.peak_rss.load(Ordering::SeqCst).max(rss_end.unwrap_or(0)),
            "rss_end_kib": rss_end,
            "cpu_secs": cpu,
            "cpu_cores_avg": cpu.map(|c| c / measured.as_secs_f64().max(0.001)),
        })
    }
}

pub(crate) fn rss_kib(pid: u32) -> Option<u64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmRSS:"))
        .and_then(|v| v.split_whitespace().next())
        .and_then(|v| v.parse().ok())
}

pub(crate) fn cpu_secs(pid: u32) -> Option<f64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // Fields after the parenthesised command name; utime/stime are 14 and 15.
    let after = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after.split_whitespace().collect();
    let utime: f64 = fields.get(11)?.parse().ok()?;
    let stime: f64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) / clock_ticks())
}

fn clock_ticks() -> f64 {
    std::process::Command::new("getconf")
        .arg("CLK_TCK")
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(100.0)
}

// ---------------------------------------------------------------------------
// Report
// ---------------------------------------------------------------------------

pub(crate) fn percentiles(samples: &mut [u32]) -> Value {
    if samples.is_empty() {
        return json!({"count": 0, "p50_ms": null, "p95_ms": null, "p99_ms": null, "max_ms": null});
    }
    samples.sort_unstable();
    let at = |q: f64| {
        let rank = ((q * samples.len() as f64).ceil() as usize).clamp(1, samples.len());
        f64::from(samples[rank - 1]) / 1000.0
    };
    json!({
        "count": samples.len(),
        "p50_ms": at(0.50),
        "p95_ms": at(0.95),
        "p99_ms": at(0.99),
        "max_ms": f64::from(samples[samples.len() - 1]) / 1000.0,
    })
}

/// Latencies in microseconds, counted in log-linear buckets: exact below
/// 256 µs, then 128 buckets per power of two (each within 0.8 % of its
/// values). Memory is bounded (at most 3,328 counters) however long the run;
/// a sorted list of every sample would take ~830 MB over a 72-hour soak.
#[derive(Debug, Default, Clone)]
pub(crate) struct Histogram {
    buckets: Vec<u64>,
    count: u64,
    max: u32,
}

impl Histogram {
    const EXACT: u32 = 256;
    const SUB: u32 = 128;

    fn bucket(value: u32) -> usize {
        if value < Self::EXACT {
            return value as usize;
        }
        let exp = 31 - value.leading_zeros(); // >= 8
        let sub = (value >> (exp - 7)) & (Self::SUB - 1);
        (Self::EXACT + (exp - 8) * Self::SUB + sub) as usize
    }

    /// The middle of the values bucket `index` holds.
    fn value_of(index: usize) -> f64 {
        let index = index as u32;
        if index < Self::EXACT {
            return f64::from(index);
        }
        let exp = (index - Self::EXACT) / Self::SUB + 8;
        let sub = (index - Self::EXACT) % Self::SUB;
        let low = f64::from(Self::SUB + sub) * f64::from(1u32 << (exp - 7));
        low + f64::from(1u32 << (exp - 7)) / 2.0
    }

    pub(crate) fn record(&mut self, value: u32) {
        let at = Self::bucket(value);
        if self.buckets.len() <= at {
            self.buckets.resize(at + 1, 0);
        }
        self.buckets[at] += 1;
        self.count += 1;
        self.max = self.max.max(value);
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        if self.buckets.len() < other.buckets.len() {
            self.buckets.resize(other.buckets.len(), 0);
        }
        for (mine, theirs) in self.buckets.iter_mut().zip(&other.buckets) {
            *mine += theirs;
        }
        self.count += other.count;
        self.max = self.max.max(other.max);
    }

    /// The same report as [`percentiles`] (nearest rank; `max_ms` exact).
    pub(crate) fn report(&self) -> Value {
        if self.count == 0 {
            return json!({"count": 0, "p50_ms": null, "p95_ms": null, "p99_ms": null, "max_ms": null});
        }
        let at = |q: f64| {
            let rank = ((q * self.count as f64).ceil() as u64).clamp(1, self.count);
            let mut seen = 0;
            for (index, n) in self.buckets.iter().enumerate() {
                seen += n;
                if seen >= rank {
                    return Self::value_of(index).min(f64::from(self.max)) / 1000.0;
                }
            }
            f64::from(self.max) / 1000.0
        };
        json!({
            "count": self.count,
            "p50_ms": at(0.50),
            "p95_ms": at(0.95),
            "p99_ms": at(0.99),
            "max_ms": f64::from(self.max) / 1000.0,
        })
    }
}

fn group_report(group: &Group) -> (Value, Value) {
    let expected = group.expected.load(Ordering::SeqCst);
    let received = group.received.load(Ordering::SeqCst);
    let samples = std::mem::take(&mut *group.samples.lock().unwrap_or_else(|e| e.into_inner()));
    (
        json!({
            "expected": expected,
            "received": received,
            "missing": expected.saturating_sub(received),
            "delivery_ratio": if expected == 0 { 1.0 } else { received as f64 / expected as f64 },
        }),
        samples.report(),
    )
}

pub(crate) fn host_profile(label: Option<&str>) -> Value {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let cpu_model = read("/proc/cpuinfo").and_then(|text| {
        text.lines()
            .find_map(|l| l.strip_prefix("model name"))
            .map(|v| v.trim_start_matches([' ', '\t', ':']).to_owned())
    });
    let mem_kib = read("/proc/meminfo").and_then(|text| {
        text.lines()
            .find_map(|l| l.strip_prefix("MemTotal:"))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok())
    });
    json!({
        "label": label,
        "os": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "kernel": read("/proc/sys/kernel/osrelease").map(|s| s.trim().to_owned()),
        "cpus": std::thread::available_parallelism().map(|n| n.get()).ok(),
        "cpu_model": cpu_model,
        "mem_total_kib": mem_kib,
        "same_host_as_server": true,
    })
}

pub(crate) fn commit(explicit: Option<&str>) -> Option<String> {
    if let Some(sha) = explicit {
        return Some(sha.to_owned());
    }
    if let Ok(sha) = std::env::var("GITHUB_SHA") {
        return Some(sha);
    }
    std::process::Command::new("git")
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
}

/// What the server's config says about TLS and history (a light scan: the
/// generator itself always connects in plaintext).
fn server_config(path: Option<&PathBuf>) -> Value {
    let Some(path) = path else {
        return json!({"known": false, "note": "pass --server-config to record the history configuration"});
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return json!({"known": false, "path": path.display().to_string()});
    };
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .collect();
    let value_of = |key: &str| {
        lines.iter().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').to_owned())
        })
    };
    let persistence = lines.contains(&"[persistence]");
    json!({
        "known": true,
        "path": path.display().to_string(),
        "history_persistence": if persistence { "sqlite" } else { "memory" },
        "history_len": value_of("history_len").unwrap_or_else(|| "500 (default)".to_owned()),
        "search": persistence && value_of("search").as_deref() != Some("false"),
        "sendq_lines": value_of("sendq_lines").unwrap_or_else(|| "2048 (default)".to_owned()),
        "plain_bind": value_of("plain_bind"),
    })
}

fn report(
    params: &Params,
    shared: &Shared,
    setup_failed: u64,
    measured: Duration,
    resources: Value,
) -> Value {
    let (normal, normal_latency) = group_report(&shared.normal);
    let (slow, slow_latency) = group_report(&shared.slow);
    let replay = {
        let mut r = shared.replay.lock().unwrap_or_else(|e| e.into_inner());
        let lines = r.lines;
        let expected = r.expected_lines;
        let failed = r.failed;
        let short = r.short;
        let mut millis: Vec<u32> = std::mem::take(&mut r.millis)
            .into_iter()
            .map(|m| m.saturating_mul(1000))
            .collect();
        json!({
            "clients": millis.len() as u64 + failed,
            "failed": failed,
            "short": short,
            "lines_expected_min": expected,
            "lines_received": lines,
            "time_to_replay": percentiles(&mut millis),
        })
    };
    let sent = shared.sent.load(Ordering::SeqCst);
    json!({
        "tool": "ferrixd loadtest traffic",
        "commit": commit(params.commit.as_deref()),
        "server_version": shared.server_version.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        "host": host_profile(params.host_label.as_deref()),
        "transport": if params.tls {
            json!({"tls": true, "note": "TLS from the generator (any certificate accepted, handshake signatures verified)"})
        } else {
            json!({"tls": false, "note": "the generator connects to a plaintext listener"})
        },
        "server_config": server_config(params.server_config.as_ref()),
        "load": params.json(),
        "measured_secs": measured.as_secs_f64(),
        "messages_sent": sent,
        "send_rate_per_sec": sent as f64 / measured.as_secs_f64().max(0.001),
        "deliveries": {"normal": normal, "slow": slow},
        "latency": {"normal": normal_latency, "slow": slow_latency},
        "disconnects": {
            "setup_failed": setup_failed,
            "setup_errors": shared.setup_errors.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            "normal": shared.normal.disconnects.load(Ordering::SeqCst),
            "slow": shared.slow.disconnects.load(Ordering::SeqCst),
            "reconnecting": shared.churn_disconnects.load(Ordering::SeqCst),
        },
        "replay": if params.profile.churns() { replay } else { Value::Null },
        "server_resources": resources,
    })
}

fn print_summary(report: &Value) {
    let ms = |v: &Value| v.as_f64().map_or("-".to_owned(), |x| format!("{x:.2}"));
    println!(
        "=== traffic: {} ===",
        report["load"]["profile"].as_str().unwrap_or("?")
    );
    println!(
        "commit {}  server {}  host {} cpus",
        report["commit"].as_str().unwrap_or("-"),
        report["server_version"].as_str().unwrap_or("-"),
        report["host"]["cpus"]
    );
    println!(
        "sent {} messages in {:.1}s ({:.0}/s)",
        report["messages_sent"],
        report["measured_secs"].as_f64().unwrap_or(0.0),
        report["send_rate_per_sec"].as_f64().unwrap_or(0.0)
    );
    for group in ["normal", "slow"] {
        let d = &report["deliveries"][group];
        if d["expected"].as_u64().unwrap_or(0) == 0 {
            continue;
        }
        let l = &report["latency"][group];
        println!(
            "{group:>6}: expected {} received {} missing {} | p50 {} ms  p95 {} ms  p99 {} ms  max {} ms",
            d["expected"], d["received"], d["missing"],
            ms(&l["p50_ms"]), ms(&l["p95_ms"]), ms(&l["p99_ms"]), ms(&l["max_ms"])
        );
    }
    let r = &report["replay"];
    if !r.is_null() {
        let t = &r["time_to_replay"];
        println!(
            "replay: {} clients ({} failed, {} short), lines {}/{} | p50 {} ms  p95 {} ms  p99 {} ms",
            r["clients"],
            r["failed"],
            r["short"],
            r["lines_received"],
            r["lines_expected_min"],
            ms(&t["p50_ms"]),
            ms(&t["p95_ms"]),
            ms(&t["p99_ms"])
        );
    }
    println!("disconnects: {}", report["disconnects"]);
    let res = &report["server_resources"];
    if res["available"] == true {
        println!(
            "server: peak RSS {} KiB, CPU {} s ({} cores avg)",
            res["rss_peak_kib"],
            ms(&res["cpu_secs"]),
            ms(&res["cpu_cores_avg"])
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_lines_of_the_history_batch_count_as_replayed() {
        assert_eq!(
            batch_opened(":irc BATCH +h1 chathistory #lt0\r\n", "chathistory"),
            Some("h1")
        );
        assert_eq!(
            batch_opened(":irc BATCH +n1 netjoin\r\n", "chathistory"),
            None
        );
        assert_eq!(batch_closed(":irc BATCH -h1\r\n"), Some("h1"));
        assert_eq!(
            batch_tag("@batch=h1;time=x :a!b@c PRIVMSG #lt0 :lt 1 2 3\r\n"),
            Some("h1")
        );
        assert_eq!(batch_tag("@time=x :a!b@c PRIVMSG #lt0 :lt 1 2 3\r\n"), None);
        assert_eq!(batch_tag(":a!b@c PRIVMSG #lt0 :x batch=h1\r\n"), None);
    }

    #[test]
    fn replay_expectations_follow_the_servers_limit() {
        let mut p = Params::defaults("127.0.0.1:6667".parse().unwrap(), Profile::Ci);
        p.prefill = 200;
        p.replay_limit = 200;
        assert_eq!((p.replay_request(), p.replay_expected()), (100, 100));
        p.replay_limit = 30;
        assert_eq!((p.replay_request(), p.replay_expected()), (30, 30));
        p.prefill = 10;
        assert_eq!(p.replay_expected(), 10);
    }

    #[tokio::test]
    async fn a_write_cut_off_mid_line_is_followed_by_nothing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let (_rd, wr) = client.into_split();
        let writer = Arc::new(tokio::sync::Mutex::new(Box::new(wr) as Writer));

        // A line far larger than the socket buffers, which the peer does not
        // read yet: its write is cut off part-way.
        let big = vec![b'x'; 32 << 20];
        let first = tokio::spawn({
            let writer = writer.clone();
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
                write_line(&writer, &big, deadline).await
            }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        // A second line already waiting for the writer when the first times out.
        let second = tokio::spawn({
            let writer = writer.clone();
            async move {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
                write_line(&writer, b"PONG :after\r\n", deadline).await
            }
        });
        assert_eq!(first.await.unwrap(), Wrote::TimedOut);
        assert_eq!(second.await.unwrap(), Wrote::Failed);

        let mut got = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut peer, &mut got)
            .await
            .unwrap();
        assert!(!got.is_empty() && got.len() < 32 << 20, "{}", got.len());
        assert!(
            got.iter().all(|b| *b == b'x'),
            "a line followed the fragment"
        );
    }

    #[tokio::test]
    async fn waiting_for_a_busy_writer_ends_at_the_deadline_without_closing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (_peer, _) = listener.accept().await.unwrap();
        let (_rd, wr) = client.into_split();
        let writer = tokio::sync::Mutex::new(Box::new(wr) as Writer);
        let held = writer.lock().await;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(50);
        assert_eq!(
            write_line(&writer, b"PING x\r\n", deadline).await,
            Wrote::TimedOut
        );
        drop(held);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert_eq!(
            write_line(&writer, b"PING x\r\n", deadline).await,
            Wrote::Done
        );
    }

    #[test]
    fn percentiles_use_nearest_rank() {
        let mut samples: Vec<u32> = (1..=100).map(|ms| ms * 1000).collect();
        let p = percentiles(&mut samples);
        assert_eq!(p["p50_ms"], 50.0);
        assert_eq!(p["p95_ms"], 95.0);
        assert_eq!(p["p99_ms"], 99.0);
        assert_eq!(p["max_ms"], 100.0);
        assert_eq!(percentiles(&mut [])["count"], 0);
    }

    #[test]
    fn the_histogram_reports_what_the_sorted_samples_do() {
        // Exact below 256 µs, within 0.8 % above; max exact; merges add up.
        let values: Vec<u32> = (1..=100_000).map(|i| i * 37 % 2_000_000 + 1).collect();
        let mut sorted = values.clone();
        let exact = percentiles(&mut sorted);
        let (mut a, mut b) = (Histogram::default(), Histogram::default());
        for (i, v) in values.iter().enumerate() {
            if i % 2 == 0 {
                a.record(*v)
            } else {
                b.record(*v)
            }
        }
        a.merge(&b);
        let bucketed = a.report();
        assert_eq!(bucketed["count"], exact["count"]);
        assert_eq!(bucketed["max_ms"], exact["max_ms"]);
        for key in ["p50_ms", "p95_ms", "p99_ms"] {
            let (got, want) = (
                bucketed[key].as_f64().unwrap(),
                exact[key].as_f64().unwrap(),
            );
            assert!((got - want).abs() <= want * 0.008, "{key}: {got} vs {want}");
        }
        let mut small = Histogram::default();
        for v in [100, 200, 255] {
            small.record(v);
        }
        assert_eq!(small.report()["p50_ms"], 0.2);
        assert!(Histogram::bucket(u32::MAX) < 3_328);
        assert_eq!(Histogram::default().report()["count"], 0);
    }

    #[test]
    fn load_lines_parse_with_and_without_tags() {
        assert_eq!(
            load_stamp(":a!b@c PRIVMSG #lt0 :lt 3 7 123456\r\n"),
            Some(123_456)
        );
        assert_eq!(
            load_stamp("@time=x :a!b@c PRIVMSG #lt0 :lt 3 7 99\r\n"),
            Some(99)
        );
        assert_eq!(load_stamp(":a!b@c PRIVMSG #lt0 :history 3 7\r\n"), None);
        assert_eq!(word("@t=1 :srv 001 nick :hi", 1), Some("001"));
    }

    #[test]
    fn roles_never_make_a_sender_slow_and_count_every_receiver() {
        let addr: SocketAddr = "127.0.0.1:6667".parse().unwrap();
        let p = Params::defaults(addr, Profile::SlowReceivers);
        let slow: Vec<usize> = (0..p.clients)
            .filter(|&id| p.role(id) == Role::Slow)
            .collect();
        assert_eq!(slow.len(), p.slow);
        assert!(slow.iter().all(|&id| !p.is_sender(id)));
        // With 100 clients in one channel of 20 senders, a stride over all
        // ids would land on senders; the pick counts eligible clients only.
        let mut q = Params::defaults(addr, Profile::SlowReceivers);
        q.clients = 100;
        q.channel_size = 0;
        assert!(q.pick_slow());
        assert_eq!(
            (0..q.clients)
                .filter(|&id| q.role(id) == Role::Slow)
                .count(),
            q.slow
        );
        q.slow = 81;
        assert!(!q.pick_slow());
        let r = Params::defaults(addr, Profile::ReconnectReplay);
        let churn = (0..r.clients)
            .filter(|&id| r.role(id) == Role::Churn)
            .count();
        assert_eq!(churn, r.clients - r.channels() * r.stable_per_channel);
        assert!((0..r.clients)
            .filter(|&id| r.is_sender(id))
            .all(|id| r.role(id) == Role::Normal));
    }
}
