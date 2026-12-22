#!/usr/bin/env python3
"""Tests of ircclient.py: `python3 ci/upgrade/test_ircclient.py`."""

from __future__ import annotations

import argparse
import tempfile
import unittest
from pathlib import Path

import ircclient


class NewDir(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.dir = Path(scratch.name).resolve()

    def test_a_new_or_empty_directory_is_accepted(self):
        self.assertEqual(ircclient.new_dir(str(self.dir)), self.dir)
        self.assertEqual(ircclient.new_dir(str(self.dir / "new")), self.dir / "new")

    def test_existing_files_are_refused_and_kept(self):
        file = self.dir / "precious"
        file.write_text("data")
        for path in (self.dir, file):
            with self.subTest(path), self.assertRaises(argparse.ArgumentTypeError):
                ircclient.new_dir(str(path))
        self.assertEqual(file.read_text(), "data")


if __name__ == "__main__":
    unittest.main()
