#!/usr/bin/env python3
"""Summarise a soak run (`loadtest traffic --profile soak --out report.json`).

    summarize.py report.json [--summary summary.md] [--max-rss-growth 0.10]

Compares the start of the run (after a warm-up of the first 10 % of the
samples) with its end (the last 10 %): server RSS, CPU, delivery latency
p50/p99, and the database's growth per hour. It flags

* **RSS growth** past `--max-rss-growth` (relative, after warm-up) — memory
  that keeps growing under a steady load is a leak suspect;
* **latency drift**: end-of-run p99 more than twice the start's;
* **losses**: missing deliveries, disconnects, missing, failed or short replays.

and exits 1 when any is flagged. The full time series stays in the report.
"""

from __future__ import annotations

import argparse
import json
import os
import statistics
import sys


def mean(values):
    values = [v for v in values if v is not None]
    return statistics.fmean(values) if values else None


def replays_expected(r: dict) -> int:
    """The replays the storms ask for: in each, every client that is not a
    stable one reconnects once."""
    load = r["load"]
    return r["storms"] * (load["clients"] - load["channels"] * load["stable_per_channel"])


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("report")
    ap.add_argument("--summary", default=os.environ.get("GITHUB_STEP_SUMMARY"))
    ap.add_argument("--max-rss-growth", type=float, default=0.10)
    args = ap.parse_args()
    with open(args.report) as fh:
        r = json.load(fh)
    series = r.get("timeseries") or []
    if len(series) < 10:
        print(f"soak: only {len(series)} samples; run longer (or sample more often) for a summary")
        return 1
    k = max(1, len(series) // 10)
    start, end = series[k : 2 * k], series[-k:]

    def window(samples):
        return {
            "t_secs": [samples[0]["t_secs"], samples[-1]["t_secs"]],
            "rss_mib": mean(s["server_rss_kib"] for s in samples) / 1024 if samples[0]["server_rss_kib"] else None,
            "cpu_cores": mean(s["server_cpu_cores"] for s in samples),
            "p50_ms": mean(s["latency_normal"].get("p50_ms") for s in samples),
            "p99_ms": mean(s["latency_normal"].get("p99_ms") for s in samples),
        }

    a, b = window(start), window(end)
    hours = (series[-1]["t_secs"] - series[0]["t_secs"]) / 3600 or 1
    db = [s["db_bytes"] for s in series if s.get("db_bytes") is not None]
    db_growth = (db[-1] - db[0]) / hours if len(db) > 1 else None
    normal = r["deliveries"]["normal"]
    replay = r.get("replay") or {}
    flags = []
    if a["rss_mib"] and b["rss_mib"] and (b["rss_mib"] - a["rss_mib"]) / a["rss_mib"] > args.max_rss_growth:
        flags.append(f"server RSS grew {a['rss_mib']:.1f} → {b['rss_mib']:.1f} MiB after warm-up")
    if a["p99_ms"] and b["p99_ms"] and b["p99_ms"] > 2 * a["p99_ms"] and b["p99_ms"] - a["p99_ms"] > 1:
        flags.append(f"p99 latency drifted {a['p99_ms']:.2f} → {b['p99_ms']:.2f} ms")
    if normal["missing"]:
        flags.append(f"{normal['missing']} of {normal['expected']} deliveries missing")
    # Unexpected closes only: the storms' own reconnects are not counted.
    if any(r["disconnects"].get(k) for k in ("normal", "slow", "reconnecting", "setup_failed")):
        flags.append(f"disconnects: {r['disconnects']}")
    attempts, due = replay.get("clients", 0), replays_expected(r)
    if attempts < due:
        flags.append(f"only {attempts} of {due} replays were attempted")
    if replay.get("failed"):
        flags.append(f"{replay['failed']} of {replay['clients']} replays failed")
    if replay.get("short"):
        flags.append(f"{replay['short']} of {replay['clients']} replays returned fewer lines than stored")

    def f(v, unit=""):
        return "–" if v is None else f"{v:.2f}{unit}"

    ba = r.get("before_after", {})
    lines = [
        f"## Soak: {r['load']['duration_secs'] / 3600:.1f} h, {r['load']['clients']} clients, {r['storms']} reconnect storms",
        "",
        "| | start (after warm-up) | end | change |",
        "| --- | ---: | ---: | ---: |",
        f"| server RSS | {f(a['rss_mib'], ' MiB')} | {f(b['rss_mib'], ' MiB')} | {f((b['rss_mib'] or 0) - (a['rss_mib'] or 0), ' MiB')} |",
        f"| server CPU | {f(a['cpu_cores'], ' cores')} | {f(b['cpu_cores'], ' cores')} | |",
        f"| latency p50 | {f(a['p50_ms'], ' ms')} | {f(b['p50_ms'], ' ms')} | |",
        f"| latency p99 | {f(a['p99_ms'], ' ms')} | {f(b['p99_ms'], ' ms')} | |",
        "",
        (
            f"- Deliveries: {normal['received']} of {normal['expected']} ({normal['missing']} missing); "
            f"replays: {replay.get('clients', 0)} ({replay.get('failed', 0)} failed, {replay.get('short', 0)} short)."
        ),
        (
            f"- Database: {f(db[0] / 1e6 if db else None, ' MB')} → {f(db[-1] / 1e6 if db else None, ' MB')}"
            f" ({f(db_growth / 1e6 if db_growth is not None else None, ' MB/h')})."
        ),
        (
            f"- Server RSS before the first client / after the last left: "
            f"{f((ba.get('server_rss_before_kib') or 0) / 1024, ' MiB')} / {f((ba.get('server_rss_after_kib') or 0) / 1024, ' MiB')}."
        ),
        "",
        "**Flags:** " + ("; ".join(flags) if flags else "none"),
    ]
    text = "\n".join(lines) + "\n"
    print(text)
    if args.summary:
        with open(args.summary, "a") as out:
            out.write(text)
    return 1 if flags else 0


if __name__ == "__main__":
    sys.exit(main())
