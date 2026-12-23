#!/usr/bin/env python3
"""Tests of catalog.py: what an entry may not get wrong."""

import json
import tomllib
import unittest

import catalog

ABI = json.loads(catalog.ABI.read_text())


def entry(name: str, **changes) -> dict:
    return tomllib.loads((catalog.CATALOG / f"{name}.toml").read_text()) | changes


class Entries(unittest.TestCase):
    def problems(self, name: str, **changes) -> str:
        return "\n".join(catalog.check_entry(entry(name, **changes), ABI))

    def test_the_catalog_is_valid(self):
        self.assertEqual(catalog.load()[1], [])

    def test_fields_are_complete_and_known(self):
        self.assertEqual(catalog.check_fields(entry("greeter")), [])
        self.assertIn("`name` is missing", catalog.check_fields({}))
        self.assertIn("unknown field `stars`", catalog.check_fields(entry("greeter", stars=5)))
        self.assertIn("`abi` has to be a int", catalog.check_fields(entry("greeter", abi="3")))

    def test_versions_have_to_fit(self):
        self.assertIn("not one of", self.problems("greeter", abi=9))
        self.assertIn("does not provide ABI 4", self.problems("flauschcode-chanbot", ferrixd="1.3.0"))
        self.assertIn("needs ABI 4", self.problems("flauschcode-seen", capabilities=["bot"]))

    def test_grants_have_to_match_the_configuration(self):
        self.assertIn("`config` grants", self.problems("flauschcode-seen", capabilities=["send_message", "kline"]))
        self.assertIn("unknown capability", self.problems("flauschcode-seen", capabilities=["root"]))

    def test_official_entries_match_the_manifest(self):
        self.assertIn("the manifest says", self.problems("greeter", version="9.9.9"))

    def test_community_entries_name_a_fixed_revision(self):
        self.assertIn("needs `revision`", self.problems("flauschcode-seen", revision="main"))
        self.assertEqual(self.problems("flauschcode-seen", revision="v1.2.0"), "")

    def test_nothing_can_be_smuggled_into_the_page(self):
        self.assertIn("https://", self.problems("flauschcode-seen", source="javascript:alert(1)"))
        self.assertIn("`summary` may not", self.problems("flauschcode-seen", summary="<b>x</b>"))
        self.assertIn("no HTML", self.problems("flauschcode-seen", description="<script>"))


if __name__ == "__main__":
    unittest.main()
