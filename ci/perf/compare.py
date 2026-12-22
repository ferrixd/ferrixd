#!/usr/bin/env python3
"""Performance regression check: the same benchmark on two builds, on the
same machine, interleaved.

    compare.py --base BASE_FERRIXD --head HEAD_FERRIXD --loadtest LOADTEST
               [--rounds 3] [--out perf-report.json] [--summary summary.md]
               [--fail-on-regression]

Each round runs both builds in turn (ABBA order: base, head, head, base, …),
each on a fresh server and an empty database:

* `loadtest traffic --profile bench`: message throughput, end-to-end
  latency (p50/p95/p99), server CPU per 1,000 deliveries, peak RSS, losses;
* `loadtest connect --tls --count 500`: TLS setup latency and server RSS
  per connection.

The metrics, tolerances and the definition of the benchmark are in
`ci/perf/baseline.json`. A metric regresses when the head's median is worse
than the base's median by more than its relative tolerance *and* its
absolute floor (so a 0.2 ms → 0.3 ms move is not a "50 % regression").
Measurement noise is handled by running both builds on the same runner in
alternating order, comparing medians, and calling a metric *inconclusive*
(reported, never failed) when the spread of either side's rounds is wider
than the tolerance itself.

Regressions are printed, written to the JSON report and the Markdown
summary, and emitted as GitHub `::warning::` annotations; with
`--fail-on-regression` a regression past the metric's `fail` tolerance
makes the exit status 1. Lost deliveries or setup failures always fail.
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import signal
import socket
import statistics
import subprocess  # nosec B404  -- runs only the binaries the operator names
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
CONFIG = """\
[server]
name = "perf.ferrixd.local"
network = "perf"
tls_bind = "127.0.0.1:{tls}"
plain_bind = "127.0.0.1:{plain}"

[tls]
self_signed_dev = true
dev_hostnames = ["localhost"]

[limits]
max_clients_per_ip = 200000
max_channels = 100

[persistence]
path = "{db}"
"""



def executable(path: str) -> str:
    """argparse type for a binary to run: an existing executable regular
    file, returned as its resolved absolute path."""
    resolved = Path(path).resolve()
    if not resolved.is_file() or not os.access(resolved, os.X_OK):
        raise argparse.ArgumentTypeError(f"not an executable file: {path}")
    return str(resolved)


def wait_port(port: int, timeout: float = 30) -> None:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            socket.create_connection(("127.0.0.1", port), timeout=1).close()
            return
        except OSError:
            time.sleep(0.1)
    raise RuntimeError(f"server did not listen on {port}")


def run_side(binary: str, loadtest: str, bench: dict, port: int) -> dict:
    """One fresh server; the traffic benchmark, then the TLS connect one."""
    work = Path(tempfile.mkdtemp(prefix="ferrixd-perf-"))
    config = work / "ferrixd.toml"
    config.write_text(CONFIG.format(plain=port, tls=port + 30, db=work / "perf.db"))
    log = (work / "server.log").open("wb")
    cmd = [binary, "-c", str(config), "--log", "warn"]
    server = subprocess.Popen(cmd, cwd=work, stdout=log, stderr=subprocess.STDOUT)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
    try:
        wait_port(port)
        wait_port(port + 30)
        traffic_out = work / "traffic.json"
        cmd = [loadtest, "traffic", f"127.0.0.1:{port}", *bench["traffic"], "--server-pid", str(server.pid),
               "--server-config", str(config), "--out", str(traffic_out)]
        subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
        connect_out = work / "connect.json"
        cmd = [loadtest, "connect", f"127.0.0.1:{port + 30}", *bench["connect"], "--server-pid", str(server.pid),
               "--out", str(connect_out)]
        subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)  # nosec B603  # nosemgrep  -- argument list, no shell; the binary is validated by executable()
        traffic = json.loads(traffic_out.read_text())
        connect = json.loads(connect_out.read_text())
    finally:
        server.send_signal(signal.SIGTERM)
        try:
            server.wait(timeout=30)
        except subprocess.TimeoutExpired:
            server.kill()
        shutil.rmtree(work, ignore_errors=True)

    normal = traffic["deliveries"]["normal"]
    secs = traffic["measured_secs"]
    res = traffic["server_resources"]
    return {
        "deliveries_per_sec": normal["received"] / secs,
        "delivery_ratio": normal["delivery_ratio"],
        "missing": normal["missing"] + traffic["disconnects"]["setup_failed"],
        "latency_p50_ms": traffic["latency"]["normal"]["p50_ms"],
        "latency_p95_ms": traffic["latency"]["normal"]["p95_ms"],
        "latency_p99_ms": traffic["latency"]["normal"]["p99_ms"],
        "cpu_ms_per_1k_deliveries": (res["cpu_secs"] or 0) * 1e6 / max(normal["received"], 1),
        "rss_peak_mib": res["rss_peak_kib"] / 1024,
        "tls_setup_p95_ms": connect["setup_ms"]["total"]["p95_ms"],
        "tls_cpu_ms_per_connection": connect["server_resources"]["cpu_ms_per_connection_setup"],
        "rss_kib_per_tls_connection": connect["server_resources"]["rss_per_connection_kib"],
        "connect_failed": connect["failed"],
        "connect_closed": connect["closed_during_ramp"] + connect["closed_during_hold"],
    }


def correctness_failures(runs: dict[str, list[dict]]) -> list[str]:
    """What went wrong in the rounds, whatever they measured: lost messages,
    and TLS connections that failed or that the server closed early."""
    return [
        f"{side} round {i}: {x['missing']} lost deliveries / setup failures, {x['connect_failed']} failed "
        f"and {x['connect_closed']} closed TLS connections"
        for side in ("base", "head")
        for i, x in enumerate(runs[side], 1)
        if x["missing"] or x["connect_failed"] or x["connect_closed"]
    ]


def judge(name: str, spec: dict, base: list[float], head: list[float]) -> dict:
    b, h = statistics.median(base), statistics.median(head)
    worse_up = spec["better"] == "lower"
    delta = (h - b) if worse_up else (b - h)  # > 0: head is worse
    rel = delta / b if b else 0.0
    spread = max(
        (max(v) - min(v)) / statistics.median(v) if statistics.median(v) else 0.0
        for v in (base, head)
    )
    verdict = "ok"
    if delta > spec.get("floor", 0) and rel > spec["warn"]:
        verdict = "regression"
        if rel > spec["fail"]:
            verdict = "major regression"
        if spread > spec["warn"]:
            verdict = "inconclusive"
    elif -delta > spec.get("floor", 0) and -rel > spec["warn"] and spread <= spec["warn"]:
        verdict = "improvement"
    return {
        "metric": name,
        "unit": spec["unit"],
        "better": spec["better"],
        "base_median": round(b, 4),
        "head_median": round(h, 4),
        "change_pct": round((h - b) / b * 100, 1) if b else None,
        "spread_pct": round(spread * 100, 1),
        "warn_pct": spec["warn"] * 100,
        "fail_pct": spec["fail"] * 100,
        "verdict": verdict,
        "base_rounds": [round(x, 4) for x in base],
        "head_rounds": [round(x, 4) for x in head],
    }


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--base", required=True, type=executable)
    ap.add_argument("--head", required=True, type=executable)
    ap.add_argument("--loadtest", required=True, type=executable)
    ap.add_argument("--rounds", type=int, default=3)
    ap.add_argument("--port", type=int, default=17667)
    ap.add_argument("--baseline", default=str(HERE / "baseline.json"))
    ap.add_argument("--out")
    ap.add_argument("--summary", default=os.environ.get("GITHUB_STEP_SUMMARY"))
    ap.add_argument("--fail-on-regression", action="store_true")
    args = ap.parse_args()
    baseline = json.loads(Path(args.baseline).read_text())
    bench = baseline["benchmark"]

    runs: dict[str, list[dict]] = {"base": [], "head": []}
    for r in range(args.rounds):
        order = ["base", "head"] if r % 2 == 0 else ["head", "base"]
        for side in order:
            binary = args.base if side == "base" else args.head
            print(f"perf: round {r + 1}/{args.rounds}: {side}", flush=True)
            runs[side].append(run_side(binary, args.loadtest, bench, args.port))

    results = [
        judge(name, spec, [x[name] for x in runs["base"]], [x[name] for x in runs["head"]])
        for name, spec in baseline["metrics"].items()
    ]
    correctness = correctness_failures(runs)
    report = {
        "tool": "ci/perf/compare.py",
        "rounds": args.rounds,
        "benchmark": bench,
        "results": results,
        "correctness_failures": correctness,
        "raw": runs,
    }
    if args.out:
        Path(args.out).write_text(json.dumps(report, indent=2))

    lines = [
        "## Performance comparison (base vs head, same runner)",
        "",
        f"{args.rounds} interleaved rounds per build; medians compared. Tolerances: `ci/perf/baseline.json`.",
        "",
        "| Metric | Base | Head | Change | Spread | Verdict |",
        "| --- | ---: | ---: | ---: | ---: | --- |",
    ]
    for x in results:
        lines.append(
            f"| {x['metric']} ({x['unit']}, {x['better']} is better) | {x['base_median']} | {x['head_median']} "
            f"| {x['change_pct']} % | {x['spread_pct']} % | {x['verdict']} |"
        )
    for c in correctness:
        lines.append(f"\n**Correctness:** {c}")
    text = "\n".join(lines) + "\n"
    print(text)
    if args.summary:
        with open(args.summary, "a") as f:
            f.write(text)

    failed = bool(correctness)
    for x in results:
        if x["verdict"] in ("regression", "major regression"):
            msg = (f"{x['metric']}: {x['base_median']} → {x['head_median']} {x['unit']} "
                   f"({x['change_pct']} %, tolerance {x['warn_pct']:.0f} %)")
            print(f"::warning title=Performance {x['verdict']}::{msg}")
            if x["verdict"] == "major regression" and args.fail_on_regression:
                failed = True
    for c in correctness:
        print(f"::error title=Benchmark correctness::{c}")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
