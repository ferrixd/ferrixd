//! SQLite message-archive benchmark: write throughput, search latency,
//! concurrent writes and searches, disk use and startup cost as the archive
//! grows.
//!
//! It drives the daemon's own code — the write-behind writer
//! (`persist::open_with_retention`) and the `SEARCH` index
//! (`search::SearchIndex`) — on a scratch database, without a network
//! server, so the numbers isolate the storage layer.
//!
//! ```sh
//! cargo run --release -p ferrixd --example archive_bench -- \
//!     --dir /tmp/archive --stages 100000,1000000,10000000 --out archive.json
//! ```
//!
//! Flags: `--dir` (scratch directory, wiped), `--stages` (archive sizes, in
//! messages, ascending), `--channels` (targets the messages are spread over,
//! named `#lt0…` like the load generator's), `--queries` (runs per search
//! kind and stage), `--concurrent-secs` (length of the mixed phase per
//! stage), `--search-threads` (searchers in the mixed phase),
//! `--write-rate` (messages/s offered in the mixed phase), `--startup`
//! (also time a restart with the default retention, on a copy), `--retain`
//! (keep the archive within this window while writing, as the server does
//! with `retain_messages`; default: keep everything, so the stages grow one
//! archive), `--out`.
//! See `docs/internals/benchmarks.md` for the results and their reading.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use ferrixd::history::{MessageKind, PersistOp, PersistSink, StoredMessage};
use ferrixd::search::{Query, SearchIndex};
use serde_json::{Value, json};

/// Words of the generated bodies, by rough frequency class: a few very
/// common words, a middle class, and rare ones, so text searches hit large
/// and small posting lists.
const COMMON: &[&str] = &["the", "and", "is", "to", "it", "ok", "yes", "that"];
const MIDDLE: &[&str] = &[
    "server", "deploy", "channel", "message", "network", "release", "client", "build", "config",
    "restart", "latency", "history", "search", "backup", "plugin", "upload", "account", "ticket",
    "review", "branch",
];
const RARE_COUNT: u64 = 5000;

struct Args {
    dir: PathBuf,
    stages: Vec<u64>,
    channels: u64,
    queries: usize,
    concurrent: Duration,
    search_threads: usize,
    write_rate: u64,
    startup: bool,
    out: Option<PathBuf>,
    retain: Option<u64>,
}

/// One flag's value, or what is wrong with it.
fn number<T: std::str::FromStr + PartialOrd>(flag: &str, value: &str, min: T) -> Result<T, String> {
    match value.trim().parse() {
        Ok(n) if n >= min => Ok(n),
        _ => Err(format!("{flag}: invalid value {value:?}")),
    }
}

fn parse(mut flags: impl Iterator<Item = String>) -> Result<Args, String> {
    let mut a = Args {
        dir: PathBuf::new(),
        stages: vec![100_000, 1_000_000],
        channels: 50,
        queries: 50,
        concurrent: Duration::from_secs(20),
        search_threads: 4,
        write_rate: 2000,
        startup: true,
        out: None,
        retain: None,
    };
    while let Some(flag) = flags.next() {
        let f = flag.as_str();
        let v = flags
            .next()
            .ok_or_else(|| format!("{f}: unknown flag or missing value"))?;
        match f {
            "--dir" => a.dir = PathBuf::from(v),
            "--stages" => {
                a.stages = v
                    .split(',')
                    .map(|s| number(f, s, 1))
                    .collect::<Result<_, _>>()?;
            }
            "--channels" => a.channels = number(f, &v, 1)?,
            "--queries" => a.queries = number(f, &v, 1)?,
            "--concurrent-secs" => {
                a.concurrent = Duration::try_from_secs_f64(number(f, &v, 0.0)?)
                    .map_err(|e| format!("{f}: {e}"))?;
            }
            "--search-threads" => a.search_threads = number(f, &v, 0)?,
            "--write-rate" => a.write_rate = number(f, &v, 1)?,
            "--startup" => a.startup = number(f, &v, false)?,
            "--out" => a.out = Some(PathBuf::from(v)),
            "--retain" => a.retain = Some(number(f, &v, 1)?),
            _ => return Err(format!("unknown flag {f}")),
        }
    }
    // Never clear a directory given on the command line: it must be new, or
    // empty.
    if a.dir.as_os_str().is_empty() {
        return Err("--dir <new directory> is required".to_owned());
    }
    if a.dir.exists() && !std::fs::read_dir(&a.dir).is_ok_and(|mut d| d.next().is_none()) {
        return Err(format!(
            "--dir {}: not an empty directory; remove it first or name a new one",
            a.dir.display()
        ));
    }
    a.stages.sort_unstable();
    Ok(a)
}

/// A small deterministic generator (xorshift), so every run writes the
/// same archive.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Message `n` of the archive: channel, sender and a body of 6–20 words.
fn message(n: u64, channels: u64, rng: &mut Rng, base_ms: u64) -> (String, StoredMessage) {
    let channel = n % channels;
    let sender = rng.below(500);
    let words = 6 + rng.below(15);
    let mut body = String::with_capacity(120);
    for w in 0..words {
        if w > 0 {
            body.push(' ');
        }
        let class = rng.below(100);
        if class < 55 {
            body.push_str(COMMON[rng.below(COMMON.len() as u64) as usize]);
        } else if class < 95 {
            body.push_str(MIDDLE[rng.below(MIDDLE.len() as u64) as usize]);
        } else {
            body.push_str(&format!("rare{}", rng.below(RARE_COUNT)));
        }
    }
    let target = format!("#lt{channel}");
    (
        target.clone(),
        StoredMessage {
            withheld_from: None,
            tags: None,
            bot: false,
            msgid: format!("BEN-{n:x}"),
            time_ms: base_ms + n * 10,
            source: format!("user{sender}!u{sender}@bench.example"),
            account: Some(format!("user{sender}")),
            kind: MessageKind::PrivMsg,
            target,
            text: body,
        },
    )
}

fn db_bytes(path: &Path) -> u64 {
    ["", "-wal", "-shm"]
        .iter()
        .map(|s| {
            let mut name = path.as_os_str().to_owned();
            name.push(s);
            std::fs::metadata(PathBuf::from(name)).map_or(0, |m| m.len())
        })
        .sum()
}

fn percentiles(samples: &mut [u64]) -> Value {
    if samples.is_empty() {
        return json!({"count": 0});
    }
    samples.sort_unstable();
    let at = |q: f64| {
        let rank = ((q * samples.len() as f64).ceil() as usize).clamp(1, samples.len());
        samples[rank - 1] as f64 / 1000.0
    };
    json!({
        "count": samples.len(),
        "p50_ms": at(0.50),
        "p95_ms": at(0.95),
        "p99_ms": at(0.99),
        "max_ms": samples[samples.len() - 1] as f64 / 1000.0,
    })
}

/// The search kinds measured; `i` rotates channels and words.
fn query(kind: &str, i: usize, channels: u64) -> Query {
    let channel = format!("#lt{}", i as u64 % channels);
    let mut q = Query {
        limit: 100,
        ..Query::default()
    };
    match kind {
        // One channel, a word in about every other message.
        "channel_common_word" => {
            q.targets = vec![channel];
            q.text = Some(COMMON[i % COMMON.len()].to_owned());
        }
        // One channel, a word in ~1 of 40 messages.
        "channel_middle_word" => {
            q.targets = vec![channel];
            q.text = Some(MIDDLE[i % MIDDLE.len()].to_owned());
        }
        // One channel, a word in ~1 of 15,000 messages: few or no hits, so
        // the whole posting list is read.
        "channel_rare_word" => {
            q.targets = vec![channel];
            q.text = Some(format!("rare{}", i as u64 * 97 % RARE_COUNT));
        }
        // Two words (both must occur), one with a prefix match.
        "channel_two_words_prefix" => {
            q.targets = vec![channel];
            q.text = Some(format!("{} dep", MIDDLE[i % MIDDLE.len()]));
        }
        // Every channel a member of all of them would see.
        "all_channels_middle_word" => {
            q.targets = (0..channels).map(|c| format!("#lt{c}")).collect();
            q.text = Some(MIDDLE[i % MIDDLE.len()].to_owned());
        }
        // No text: the newest messages of one sender in a channel.
        "channel_from_sender" => {
            q.targets = vec![channel];
            q.from = Some(format!("user{}", i % 500));
        }
        _ => unreachable!(),
    }
    q
}

const KINDS: &[&str] = &[
    "channel_common_word",
    "channel_middle_word",
    "channel_rare_word",
    "channel_two_words_prefix",
    "all_channels_middle_word",
    "channel_from_sender",
];

fn main() {
    let args = parse(std::env::args().skip(1)).unwrap_or_else(|e| {
        eprintln!("archive_bench: {e}");
        std::process::exit(64)
    });
    std::fs::create_dir_all(&args.dir).expect("creating --dir");
    let db = args.dir.join("archive.db");
    let base_ms = 1_700_000_000_000u64;

    // By default keep everything: the stages grow one archive.
    let (_, sink) =
        ferrixd::persist::open_with_retention(&db.display().to_string(), 0, args.retain)
            .expect("opening the archive");
    let progress = sink.progress().clone();
    let index = SearchIndex::open(&db, 100).expect("opening the search index");
    let sink = Arc::new(sink);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut written = 0u64;
    let mut stages = Vec::new();

    for &target in &args.stages {
        eprintln!("archive: growing to {target} messages");
        // 1. Bulk write through the write-behind queue, keeping at most
        // 50,000 operations in flight (the queue is unbounded).
        let started = Instant::now();
        let first = written;
        while written < target {
            while progress.pending() > 50_000 {
                std::thread::sleep(Duration::from_millis(2));
            }
            let (folded, msg) = message(written, args.channels, &mut rng, base_ms);
            assert!(
                sink.send(PersistOp::Store(folded, Arc::new(msg))),
                "the history writer stopped"
            );
            written += 1;
        }
        drain(&sink);
        let secs = started.elapsed().as_secs_f64();
        // Saved now: the mixed phase below writes more rows.
        let bulk_rows = written - first;
        let bulk_rate = bulk_rows as f64 / secs.max(0.001);
        eprintln!("archive: {bulk_rows} rows in {secs:.1}s ({bulk_rate:.0}/s)");

        // 2. Disk: as the server leaves it (WAL included), then checkpointed.
        settle(&db);
        let bytes_wal = db_bytes(&db);
        let check = rusqlite::Connection::open(&db).unwrap();
        let _: (i64, i64, i64) = check
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        let bytes = db_bytes(&db);
        // The rows these bytes hold (with retention, fewer than written).
        let stored: i64 = check
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
            .unwrap();
        let page_size: i64 = check
            .query_row("PRAGMA page_size", [], |r| r.get(0))
            .unwrap();
        // Per-object sizes, where SQLite was built with DBSTAT.
        let breakdown: Value = check
            .prepare(
                "SELECT CASE WHEN name LIKE 'history_fts%' THEN 'search_index'
                             WHEN name = 'history' THEN 'messages'
                             WHEN name LIKE 'idx_history%' THEN 'message_indexes'
                             ELSE 'other' END AS part, SUM(pgsize)
                 FROM dbstat GROUP BY part",
            )
            .and_then(|mut s| {
                let rows =
                    s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
                let mut m = serde_json::Map::new();
                for row in rows {
                    let (k, v) = row?;
                    m.insert(k, json!(v));
                }
                Ok(Value::Object(m))
            })
            .unwrap_or(Value::Null);
        drop(check);

        // 3. Search latency on an idle archive.
        let mut idle = serde_json::Map::new();
        for kind in KINDS {
            let mut samples = Vec::with_capacity(args.queries);
            let mut hits = 0usize;
            for i in 0..args.queries {
                let q = query(kind, i, args.channels);
                let t = Instant::now();
                hits += index.search(&q).unwrap().len();
                samples.push(t.elapsed().as_micros() as u64);
            }
            let mut p = percentiles(&mut samples);
            p["avg_hits"] = json!(hits as f64 / args.queries as f64);
            idle.insert((*kind).to_owned(), p);
        }

        // 4. Mixed: writes at a fixed offered rate while searchers loop.
        let mixed = mixed_phase(&args, &sink, &index, &mut rng, &mut written, base_ms);

        // 5. Restart cost with the default retention (on a copy).
        let startup = if args.startup {
            Some(restart_cost(&db, &args.dir))
        } else {
            None
        };

        stages.push(json!({
            "messages": written,
            "bulk_write": {"rows": bulk_rows, "secs": secs, "rows_per_sec": bulk_rate},
            "disk": {
                "bytes_with_wal": bytes_wal,
                "bytes_checkpointed": bytes,
                "rows_stored": stored,
                "bytes_per_message": bytes as f64 / stored.max(1) as f64,
                "page_size": page_size,
                "breakdown_bytes": breakdown,
            },
            "search_idle": idle,
            "mixed": mixed,
            "restart_default_retention": startup,
        }));
    }

    let report = json!({
        "tool": "ferrixd archive_bench",
        "version": env!("CARGO_PKG_VERSION"),
        "host": {
            "cpus": std::thread::available_parallelism().map(|n| n.get()).ok(),
            "cpu_model": std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|t| t
                .lines()
                .find_map(|l| l.strip_prefix("model name"))
                .map(|v| v.trim_start_matches([' ', '\t', ':']).to_owned())),
        },
        "params": {
            "channels": args.channels,
            "queries_per_kind": args.queries,
            "concurrent_secs": args.concurrent.as_secs_f64(),
            "search_threads": args.search_threads,
            "write_rate": args.write_rate,
            "retain": args.retain,
            "body_words": "6-20 (55% common, 40% middle, 5% rare)",
        },
        "stages": stages,
    });
    let text = serde_json::to_string_pretty(&report).unwrap();
    match &args.out {
        Some(path) => std::fs::write(path, &text).unwrap(),
        None => println!("{text}"),
    }
}

/// Offer `write_rate` messages/s for `concurrent` while `search_threads`
/// threads search in a loop; report the write lag and the search latency.
fn mixed_phase(
    args: &Args,
    sink: &Arc<ferrixd::history::PersistSink>,
    index: &Arc<SearchIndex>,
    rng: &mut Rng,
    written: &mut u64,
    base_ms: u64,
) -> Value {
    let progress = sink.progress().clone();
    let stop = Arc::new(AtomicBool::new(false));
    let searches = Arc::new(AtomicU64::new(0));
    let mut threads = Vec::new();
    for t in 0..args.search_threads {
        let (index, stop, searches) = (index.clone(), stop.clone(), searches.clone());
        let channels = args.channels;
        threads.push(std::thread::spawn(move || {
            let mut samples = Vec::new();
            let mut i = t * 1000;
            while !stop.load(Ordering::Relaxed) {
                let kind = KINDS[i % KINDS.len()];
                let q = query(kind, i, channels);
                let started = Instant::now();
                let _ = index.search(&q);
                samples.push(started.elapsed().as_micros() as u64);
                searches.fetch_add(1, Ordering::Relaxed);
                i += 1;
            }
            samples
        }));
    }
    // The writer side: one message every 1/rate s; the lag is how far the
    // committed count trails what was offered, sampled every 100 ms.
    let started = Instant::now();
    let period = Duration::from_secs_f64(1.0 / args.write_rate.max(1) as f64);
    let committed_before = progress.committed.load(Ordering::SeqCst);
    let mut next = Instant::now();
    let mut lags = Vec::new();
    let mut last_sample = Instant::now();
    let mut offered = 0u64;
    while started.elapsed() < args.concurrent {
        let (folded, msg) = message(*written, args.channels, rng, base_ms);
        assert!(
            sink.send(PersistOp::Store(folded, Arc::new(msg))),
            "the history writer stopped"
        );
        *written += 1;
        offered += 1;
        next += period;
        if let Some(wait) = next.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        if last_sample.elapsed() >= Duration::from_millis(100) {
            lags.push(progress.pending());
            last_sample = Instant::now();
        }
    }
    let offered_secs = started.elapsed().as_secs_f64();
    stop.store(true, Ordering::SeqCst);
    let mut samples: Vec<u64> = threads
        .into_iter()
        .flat_map(|t| t.join().unwrap())
        .collect();
    // Rates over the whole phase: searches still running at the stop, and
    // writes committed while they finish, count with the time they took.
    let searched_secs = started.elapsed().as_secs_f64();
    let drained = Instant::now();
    drain(sink);
    let total_secs = started.elapsed().as_secs_f64();
    let committed = progress.committed.load(Ordering::SeqCst) - committed_before;
    lags.sort_unstable();
    json!({
        "offered_rows": offered,
        "offered_rows_per_sec": offered as f64 / offered_secs,
        "committed_rows_per_sec": committed as f64 / total_secs,
        "queue_lag_rows": {
            "p50": lags.get(lags.len() / 2).copied(),
            "max": lags.last().copied(),
        },
        "drain_after_secs": drained.elapsed().as_secs_f64(),
        "searches": searches.load(Ordering::SeqCst),
        "searches_per_sec": searches.load(Ordering::SeqCst) as f64 / searched_secs,
        "search_latency": percentiles(&mut samples),
        "note": "searches serialise on the index's one connection, as in the server",
    })
}

/// Wait until the writer has settled every queued operation and pruned after
/// it (the barrier is released only then), and stop the run if any failed:
/// a rejected write is not a measured one.
fn drain(sink: &PersistSink) {
    let (ack, done) = tokio::sync::oneshot::channel();
    assert!(
        sink.send(PersistOp::Flush(ack)),
        "the history writer stopped"
    );
    done.blocking_recv().expect("the history writer stopped");
    let failed = sink.progress().failed.load(Ordering::SeqCst);
    assert!(
        failed == 0,
        "{failed} history writes failed; the measurement is invalid"
    );
}

/// Wait until nothing was committed for a second: behind the last batch the
/// writer goes on pruning and merging the index until it has caught up.
fn settle(db: &Path) {
    let c = rusqlite::Connection::open(db).unwrap();
    let version = || -> i64 {
        c.query_row("PRAGMA data_version", [], |r| r.get(0))
            .unwrap()
    };
    let (mut last, mut since) = (version(), Instant::now());
    while since.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(50));
        let now = version();
        if now != last {
            (last, since) = (now, Instant::now());
        }
    }
}

/// Copy the archive and time `persist::open` with the default retention:
/// the startup prune plus loading 5,000 rows, what a restart costs.
fn restart_cost(db: &Path, dir: &Path) -> Value {
    let copy = dir.join("restart-copy.db");
    let _ = std::fs::remove_file(&copy);
    {
        let src = rusqlite::Connection::open(db).unwrap();
        src.backup(
            rusqlite::MAIN_DB,
            &copy,
            None::<fn(rusqlite::backup::Progress)>,
        )
        .unwrap();
    }
    let started = Instant::now();
    let (loaded, sink) = ferrixd::persist::open(&copy.display().to_string(), 5000).unwrap();
    let secs = started.elapsed().as_secs_f64();
    drop(sink);
    let remaining: i64 = rusqlite::Connection::open(&copy)
        .unwrap()
        .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
        .unwrap();
    let bytes = db_bytes(&copy);
    let _ = std::fs::remove_file(&copy);
    for s in ["-wal", "-shm"] {
        let mut name = copy.as_os_str().to_owned();
        name.push(s);
        let _ = std::fs::remove_file(PathBuf::from(name));
    }
    json!({
        "open_secs": secs,
        "rows_after_prune": remaining,
        "loaded": loaded.messages.len(),
        "bytes_after_prune": bytes,
        "note": "the prune deletes rows (and their search-index entries) but does not shrink the file; space is reused",
    })
}
