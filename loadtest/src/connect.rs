//! `loadtest connect` — connection density and setup cost, plaintext or TLS.
//!
//! Opens `--count` connections (at most `--concurrency` setting up at once),
//! registers each, optionally joins it to a channel of `--chan-bucket`
//! members, holds them all for `--hold` seconds, and reports:
//!
//! * the time of each setup step per connection (TCP connect, TLS
//!   handshake, registration up to `001`) as p50/p95/p99/max;
//! * the server's RSS before the first connection, once every connection is
//!   up, and the difference per connection;
//! * the server's CPU time during the ramp (per connection) and while the
//!   connections sit idle (cores);
//! * failures, with the first few errors.
//!
//! Run it once with and once without `--tls` against the same server to
//! compare the two (`ci/loadtest/ferrixd.toml` listens on both).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::AsyncBufReadExt;
use tokio::sync::Semaphore;

use crate::net::{Dialer, Reader, Writer};
use crate::traffic::{commit, cpu_secs, host_profile, percentiles, rss_kib};

#[derive(Debug)]
struct Params {
    addr: std::net::SocketAddr,
    count: usize,
    tls: bool,
    src_ips: usize,
    hold: Duration,
    concurrency: usize,
    chan_bucket: usize,
    server_pid: Option<u32>,
    host_label: Option<String>,
    commit: Option<String>,
    out: Option<PathBuf>,
}

fn usage() -> ! {
    eprintln!(
        "usage: loadtest connect <host:port> --count N [--tls] [--src-ips N] [--hold SECS]\n\
         \x20   [--concurrency N] [--chan-bucket N] [--server-pid PID] [--host-label TEXT]\n\
         \x20   [--commit SHA] [--out report.json]"
    );
    std::process::exit(64);
}

fn parse(args: &[String]) -> Params {
    let Some(addr) = args.first().and_then(|a| a.parse().ok()) else {
        usage()
    };
    let mut p = Params {
        addr,
        count: 1000,
        tls: false,
        src_ips: 1,
        hold: Duration::from_secs(20),
        concurrency: 500,
        chan_bucket: 0,
        server_pid: None,
        host_label: None,
        commit: None,
        out: None,
    };
    let mut iter = args[1..].iter();
    while let Some(flag) = iter.next() {
        let mut value = || iter.next().cloned().unwrap_or_else(|| usage());
        macro_rules! num {
            () => {
                value().parse().unwrap_or_else(|_| usage())
            };
        }
        match flag.as_str() {
            "--count" => p.count = num!(),
            "--tls" => p.tls = true,
            "--src-ips" => p.src_ips = num!(),
            "--hold" => p.hold = Duration::from_secs_f64(num!()),
            "--concurrency" => p.concurrency = num!(),
            "--chan-bucket" => p.chan_bucket = num!(),
            "--server-pid" => p.server_pid = Some(num!()),
            "--host-label" => p.host_label = Some(value()),
            "--commit" => p.commit = Some(value()),
            "--out" => p.out = Some(PathBuf::from(value())),
            _ => usage(),
        }
    }
    p.src_ips = p.src_ips.max(1);
    p.concurrency = p.concurrency.max(1);
    p
}

#[derive(Debug, Default)]
struct Samples {
    tcp: Vec<u32>,
    tls: Vec<u32>,
    register: Vec<u32>,
    total: Vec<u32>,
    errors: Vec<String>,
}

/// Run `loadtest connect …`; returns the process exit code.
pub async fn run(args: &[String]) -> i32 {
    let params = Arc::new(parse(args));
    let dialer = Dialer::new(params.tls);
    let samples = Arc::new(Mutex::new(Samples::default()));
    let failed = Arc::new(AtomicU64::new(0));
    let run_tag = format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() % 0xfffff)
    );
    eprintln!(
        "connect: {} {} connection(s) to {} from {} source IP(s)",
        params.count,
        if params.tls { "TLS" } else { "plaintext" },
        params.addr,
        params.src_ips
    );

    let rss_before = params.server_pid.and_then(rss_kib);
    let cpu_before = params.server_pid.and_then(cpu_secs);
    let gate = Arc::new(Semaphore::new(params.concurrency));
    let ramp_started = Instant::now();
    // Each connection is held (read, PINGs answered) from the moment it is
    // set up, so the first ones stay alive however long the ramp takes.
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let closed = Arc::new(AtomicU64::new(0));
    let (set_up, mut setups) = tokio::sync::mpsc::unbounded_channel::<bool>();
    let mut holders = Vec::with_capacity(params.count);
    for id in 0..params.count {
        let (gate, dialer, params, samples, failed) = (
            gate.clone(),
            dialer.clone(),
            params.clone(),
            samples.clone(),
            failed.clone(),
        );
        let (stop, closed, set_up) = (stop.clone(), closed.clone(), set_up.clone());
        let nick = format!("c{run_tag}x{id}");
        holders.push(tokio::spawn(async move {
            let Ok(permit) = gate.acquire_owned().await else {
                let _ = set_up.send(false);
                return;
            };
            let conn = match setup(&dialer, &params, id, &nick).await {
                Ok((reader, writer, step)) => {
                    drop(permit);
                    let mut s = samples.lock().unwrap_or_else(|e| e.into_inner());
                    s.tcp.push(step[0]);
                    if params.tls {
                        s.tls.push(step[1]);
                    }
                    s.register.push(step[2]);
                    s.total.push(step[0] + step[1] + step[2]);
                    Some((reader, writer))
                }
                Err(err) => {
                    failed.fetch_add(1, Ordering::SeqCst);
                    let mut s = samples.lock().unwrap_or_else(|e| e.into_inner());
                    if s.errors.len() < 5 {
                        s.errors.push(format!("client {id}: {err}"));
                    }
                    None
                }
            };
            let _ = set_up.send(conn.is_some());
            if let Some((reader, writer)) = conn {
                hold(reader, writer, stop, closed).await;
            }
        }));
    }
    drop(set_up);
    let mut established = 0usize;
    for _ in 0..params.count {
        match setups.recv().await {
            Some(true) => established += 1,
            Some(false) => {}
            // A task that panicked sends nothing; the rest still count.
            None => break,
        }
    }
    let ramp = ramp_started.elapsed();
    let cpu_ramp_end = params.server_pid.and_then(cpu_secs);
    let closed_during_ramp = closed.load(Ordering::SeqCst);
    eprintln!(
        "connect: {established} established, {} failed, in {:.1}s",
        failed.load(Ordering::SeqCst),
        ramp.as_secs_f64()
    );

    // Hold: the connections keep reading (answering PINGs); sample RSS.
    let hold_started = Instant::now();
    let mut rss_peak = 0u64;
    // The RSS once everything is up, measured after a short settle.
    tokio::time::sleep(Duration::from_secs(2).min(params.hold)).await;
    let rss_established = params.server_pid.and_then(rss_kib);
    // Divide by the connections the server still held at that sample.
    let alive = established
        .saturating_sub(usize::try_from(closed.load(Ordering::SeqCst)).unwrap_or(usize::MAX));
    while hold_started.elapsed() < params.hold {
        if let Some(rss) = params.server_pid.and_then(rss_kib) {
            rss_peak = rss_peak.max(rss);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let held = hold_started.elapsed();
    let cpu_hold_end = params.server_pid.and_then(cpu_secs);
    stop.store(true, Ordering::SeqCst);
    for holder in holders {
        let _ = tokio::time::timeout(Duration::from_secs(2), holder).await;
    }

    let mut s = std::mem::take(&mut *samples.lock().unwrap_or_else(|e| e.into_inner()));
    let per_conn_kib = match (rss_before, rss_established) {
        (Some(a), Some(b)) if alive > 0 => Some((b.saturating_sub(a)) as f64 / alive as f64),
        _ => None,
    };
    let ramp_cpu = match (cpu_before, cpu_ramp_end) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    let hold_cpu = match (cpu_ramp_end, cpu_hold_end) {
        (Some(a), Some(b)) => Some(b - a),
        _ => None,
    };
    let report = json!({
        "tool": "ferrixd loadtest connect",
        "commit": commit(params.commit.as_deref()),
        "host": host_profile(params.host_label.as_deref()),
        "transport": {"tls": params.tls},
        "load": {
            "target": params.addr.to_string(),
            "count": params.count,
            "concurrency": params.concurrency,
            "source_ips": params.src_ips,
            "chan_bucket": params.chan_bucket,
            "hold_secs": params.hold.as_secs_f64(),
        },
        "established": established,
        "failed": failed.load(Ordering::SeqCst),
        "errors": s.errors,
        "closed_during_ramp": closed_during_ramp,
        "closed_during_hold": closed.load(Ordering::SeqCst).saturating_sub(closed_during_ramp),
        "alive_at_rss_sample": alive,
        "ramp_secs": ramp.as_secs_f64(),
        "setup_rate_per_sec": established as f64 / ramp.as_secs_f64().max(0.001),
        "setup_ms": {
            "tcp_connect": percentiles(&mut s.tcp),
            "tls_handshake": if params.tls { percentiles(&mut s.tls) } else { Value::Null },
            "registration": percentiles(&mut s.register),
            "total": percentiles(&mut s.total),
            "note": "measured at the client, while up to `concurrency` connections set up at once",
        },
        "server_resources": {
            "available": rss_before.is_some(),
            "rss_before_kib": rss_before,
            "rss_established_kib": rss_established,
            "rss_peak_kib": rss_peak.max(rss_established.unwrap_or(0)),
            "rss_per_connection_kib": per_conn_kib,
            "cpu_ramp_secs": ramp_cpu,
            "cpu_ms_per_connection_setup": ramp_cpu.map(|c| c * 1000.0 / established.max(1) as f64),
            "cpu_ramp_cores_avg": ramp_cpu.map(|c| c / ramp.as_secs_f64().max(0.001)),
            "cpu_hold_cores_avg": hold_cpu.map(|c| c / held.as_secs_f64().max(0.001)),
        },
    });
    print_summary(&report);
    if let Some(path) = &params.out {
        if let Err(err) = std::fs::write(
            path,
            serde_json::to_string_pretty(&report).unwrap_or_default(),
        ) {
            eprintln!("connect: writing {}: {err}", path.display());
            return 1;
        }
        eprintln!("connect: report written to {}", path.display());
    }
    0
}

/// Connect, register and (optionally) join; the step times in µs
/// (`[tcp, tls, registration]`).
async fn setup(
    dialer: &Dialer,
    params: &Params,
    id: usize,
    nick: &str,
) -> std::io::Result<(Reader, Writer, [u32; 3])> {
    let micros = |d: Duration| u32::try_from(d.as_micros()).unwrap_or(u32::MAX);
    let (mut reader, mut writer, timing) = dialer
        .connect(params.addr, crate::net::source(id, params.src_ips))
        .await?;
    let registering = Instant::now();
    crate::net::send(
        &mut writer,
        format!("NICK {nick}\r\nUSER {nick} 0 * :load\r\n").as_bytes(),
    )
    .await?;
    let mut line = String::new();
    let mut registered = None;
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        line.clear();
        let left = deadline.saturating_duration_since(Instant::now());
        let n = tokio::time::timeout(left, reader.read_line(&mut line))
            .await
            .map_err(|_| std::io::Error::other("registration timed out"))??;
        if n == 0 {
            return Err(std::io::Error::other("closed during setup"));
        }
        let command = crate::traffic::word(&line, 1);
        if let Some(token) = line.strip_prefix("PING ") {
            crate::net::send(&mut writer, format!("PONG {token}").as_bytes()).await?;
        } else if command == Some("001") && registered.is_none() {
            registered = Some(registering.elapsed());
            match id.checked_div(params.chan_bucket) {
                Some(bucket) => {
                    crate::net::send(&mut writer, format!("JOIN #cn{bucket}\r\n").as_bytes())
                        .await?;
                }
                None => break,
            }
        } else if command == Some("366") {
            break;
        } else if matches!(command, Some("432" | "433" | "465" | "471" | "473" | "474"))
            || line.starts_with("ERROR")
        {
            return Err(std::io::Error::other(line.trim().to_owned()));
        }
    }
    let registered = registered.unwrap_or_default();
    Ok((
        reader,
        writer,
        [micros(timing.tcp), micros(timing.tls), micros(registered)],
    ))
}

async fn hold(
    mut reader: Reader,
    mut writer: Writer,
    stop: Arc<std::sync::atomic::AtomicBool>,
    closed: Arc<AtomicU64>,
) {
    // Kept across timeouts: what a cut-off `read_until` has read stays in the
    // buffer (a cut-off `read_line` would lose it).
    let mut partial = Vec::new();
    while !stop.load(Ordering::SeqCst) {
        let read = reader.read_until(b'\n', &mut partial);
        match tokio::time::timeout(Duration::from_millis(500), read).await {
            Ok(Ok(0) | Err(_)) => {
                if !stop.load(Ordering::SeqCst) {
                    closed.fetch_add(1, Ordering::SeqCst);
                }
                return;
            }
            Ok(Ok(_)) => {
                if let Some(token) = partial.strip_prefix(b"PING ") {
                    let pong = [b"PONG ", token].concat();
                    let _ = crate::net::send(&mut writer, &pong).await;
                }
                partial.clear();
            }
            Err(_) => {}
        }
    }
    let _ = crate::net::send(&mut writer, b"QUIT :done\r\n").await;
}

fn print_summary(report: &Value) {
    let ms = |v: &Value| v.as_f64().map_or("-".to_owned(), |x| format!("{x:.2}"));
    println!(
        "=== connect: {} {} ===",
        report["load"]["count"],
        if report["transport"]["tls"] == true {
            "TLS"
        } else {
            "plaintext"
        }
    );
    println!(
        "established {} failed {} in {:.1}s ({:.0}/s)",
        report["established"],
        report["failed"],
        report["ramp_secs"].as_f64().unwrap_or(0.0),
        report["setup_rate_per_sec"].as_f64().unwrap_or(0.0)
    );
    for step in ["tcp_connect", "tls_handshake", "registration", "total"] {
        let p = &report["setup_ms"][step];
        if p.is_null() {
            continue;
        }
        println!(
            "{step:>14}: p50 {} ms  p95 {} ms  p99 {} ms  max {} ms",
            ms(&p["p50_ms"]),
            ms(&p["p95_ms"]),
            ms(&p["p99_ms"]),
            ms(&p["max_ms"])
        );
    }
    let r = &report["server_resources"];
    if r["available"] == true {
        println!(
            "server: RSS {} → {} KiB ({} KiB/conn), setup CPU {} ms/conn, idle {} cores",
            r["rss_before_kib"],
            r["rss_established_kib"],
            ms(&r["rss_per_connection_kib"]),
            ms(&r["cpu_ms_per_connection_setup"]),
            ms(&r["cpu_hold_cores_avg"])
        );
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test]
    async fn a_ping_split_across_a_read_timeout_is_answered() {
        let (client, server) = tokio::io::duplex(1024);
        let (rd, wr) = tokio::io::split(client);
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = tokio::spawn(hold(
            tokio::io::BufReader::new(Box::new(rd)),
            Box::new(wr),
            stop.clone(),
            Arc::new(AtomicU64::new(0)),
        ));
        let (rd, mut wr) = tokio::io::split(server);
        let mut answers = tokio::io::BufReader::new(rd).lines();
        wr.write_all(b"PI").await.unwrap();
        // Longer than the 500 ms one read may take.
        tokio::time::sleep(Duration::from_millis(800)).await;
        wr.write_all(b"NG :token\r\n").await.unwrap();
        let answer = tokio::time::timeout(Duration::from_secs(5), answers.next_line())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(answer.as_deref(), Some("PONG :token"));
        stop.store(true, Ordering::SeqCst);
        held.await.unwrap();
    }
}
