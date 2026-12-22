#!/usr/bin/env python3
"""Tests of summarize.py: `python3 ci/soak/test_summarize.py`."""

from __future__ import annotations

import contextlib
import io
import json
import os
import tempfile
import unittest
from unittest import mock

import summarize


def report(**disconnects):
    """A soak report without a finding, but for the given disconnects."""
    return {
        "load": {"duration_secs": 3600, "clients": 10, "channels": 1, "stable_per_channel": 5},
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


def run(content):
    """The exit code and the output of `summarize.py` on this report."""
    with tempfile.TemporaryDirectory() as scratch:
        path = os.path.join(scratch, "report.json")
        with open(path, "w") as out:
            json.dump(content, out)
        # An empty --summary: a CI run must not get the test's summaries.
        argv = ["summarize.py", path, "--summary", ""]
        printed = io.StringIO()
        with mock.patch("sys.argv", argv), contextlib.redirect_stdout(printed):
            code = summarize.main()
        return code, printed.getvalue()


class Summarize(unittest.TestCase):
    def test_a_clean_run_passes(self):
        code, text = run(report())
        self.assertEqual(code, 0, text)
        self.assertIn("**Flags:** none", text)

    def test_unexpected_disconnects_of_any_group_fail_the_run(self):
        for group in ("setup_failed", "normal", "slow", "reconnecting"):
            with self.subTest(group):
                code, text = run(report(**{group: 1}))
                self.assertEqual(code, 1, text)
                self.assertIn("disconnects:", text)

    def test_missing_replay_attempts_fail_the_run(self):
        content = report()
        content["replay"]["clients"] = 9
        code, text = run(content)
        self.assertEqual(code, 1, text)
        self.assertIn("only 9 of 10 replays", text)


if __name__ == "__main__":
    unittest.main()
