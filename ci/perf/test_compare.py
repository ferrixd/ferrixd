#!/usr/bin/env python3
"""Tests of compare.py: `python3 ci/perf/test_compare.py`."""

from __future__ import annotations

import unittest

import compare


def runs(**head):
    clean = {"missing": 0, "connect_failed": 0, "connect_closed": 0}
    return {"base": [clean], "head": [clean, clean | head]}


class Correctness(unittest.TestCase):
    def test_clean_rounds_pass(self):
        self.assertEqual(compare.correctness_failures(runs()), [])

    def test_each_kind_of_failure_is_reported(self):
        for kind in ("missing", "connect_failed", "connect_closed"):
            with self.subTest(kind):
                failures = compare.correctness_failures(runs(**{kind: 1}))
                self.assertEqual(len(failures), 1)
                self.assertIn("head round 2", failures[0])


if __name__ == "__main__":
    unittest.main()
