#!/usr/bin/env python3
"""Tests of compare.py: `python3 ci/irctest/test_compare.py` (needs requirements.txt)."""

from __future__ import annotations

import subprocess  # nosec B404  -- runs compare.py
import sys
import tempfile
import unittest
from pathlib import Path

import compare

REPORT = """<testsuites><testsuite>
<testcase classname="a.T" name="ok"/>
<testcase classname="a.T" name="bad"><failure message="x"/></testcase>
<testcase classname="a.T" name="torn"/>
<testcase classname="a.T" name="torn"><error message="teardown"/></testcase>
<testcase classname="a.T" name="none"><skipped message="Unsupported capability: x"/></testcase>
</testsuite></testsuites>"""


class Compare(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.dir = Path(scratch.name)

    def run_with(self, xml: str) -> int:
        report = self.dir / "r.xml"
        report.write_text(xml)
        cmd = [sys.executable, str(compare.HERE / "compare.py"), str(report), "--out", str(self.dir / "res")]
        cmd += ["--setting", 'casemapping = "ascii"']
        return subprocess.run(cmd, capture_output=True, check=False, env={}).returncode  # nosec B603

    def test_every_outcome_is_counted_once(self):
        report = self.dir / "r.xml"
        report.write_text(REPORT)
        got = compare.outcomes(report)
        self.assertEqual(got["passed"], ["a.T::ok"])
        self.assertEqual(got["failed"], ["a.T::bad", "a.T::torn"])
        self.assertEqual(got["skipped"], {"a.T::none": "Unsupported capability: x"})

    def test_an_unlisted_failure_fails_the_run_and_is_reported(self):
        self.assertEqual(self.run_with(REPORT), 1)
        text = (self.dir / "res.md").read_text()
        self.assertIn("| 1 | 2 | 1 | ? |", text)
        self.assertIn("a.T::bad", text)
        self.assertIn('- Setting: `casemapping = "ascii"`', text)

    def test_a_clean_run_passes_and_an_empty_one_does_not(self):
        self.assertEqual(self.run_with('<testsuite><testcase classname="a" name="b"/></testsuite>'), 0)
        self.assertEqual(self.run_with("<testsuite></testsuite>"), 1)

    def test_the_deselected_count_is_read_from_pytest(self):
        self.assertEqual(compare.deselected("561/900 tests collected (339 deselected) in 1s"), 339)
        self.assertIsNone(compare.deselected("561 tests collected in 1s"))


if __name__ == "__main__":
    unittest.main()
