#!/usr/bin/env python3
"""Tests of summarize.py: `python3 ci/soak/test_summarize.py`."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import unittest

SUMMARIZE = os.path.join(os.path.dirname(os.path.abspath(__file__)), "summarize.py")


def report(**disconnects):
    """A soak report without a finding, but for the given disconnects."""
    return {
        "load": {"duration_secs": 3600, "clients": 100},
        "storms": 2,
        "timeseries": [
            {
                "t_secs": 180 * (i + 1),
                "server_rss_kib": 32768,
                "server_cpu_cores": 0.1,
                "db_bytes": 1_000_000,
                "latency_normal": {"p50_ms": 0.5, "p99_ms": 1.0},
            }
            for i in range(20)
        ],
        "deliveries": {"normal": {"expected": 10, "received": 10, "missing": 0}},
        "disconnects": {"setup_failed": 0, "normal": 0, "slow": 0, "reconnecting": 0} | disconnects,
        "replay": {"clients": 10, "failed": 0, "short": 0},
    }


def summarize(content):
    with tempfile.TemporaryDirectory() as scratch:
        path = os.path.join(scratch, "report.json")
        with open(path, "w") as out:
            json.dump(content, out)
        env = {k: v for k, v in os.environ.items() if k != "GITHUB_STEP_SUMMARY"}
        return subprocess.run([sys.executable, SUMMARIZE, path], capture_output=True, text=True, env=env)


class Summarize(unittest.TestCase):
    def test_a_clean_run_passes(self):
        run = summarize(report())
        self.assertEqual(run.returncode, 0, run.stdout + run.stderr)
        self.assertIn("**Flags:** none", run.stdout)

    def test_unexpected_disconnects_of_any_group_fail_the_run(self):
        for group in ("setup_failed", "normal", "slow", "reconnecting"):
            with self.subTest(group):
                run = summarize(report(**{group: 1}))
                self.assertEqual(run.returncode, 1, run.stdout + run.stderr)
                self.assertIn("disconnects:", run.stdout)


if __name__ == "__main__":
    unittest.main()
