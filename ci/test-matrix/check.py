#!/usr/bin/env python3
"""Check that every test docs/internals/test-matrix.md names exists.

A reference is `file::…::name` in backticks: `integration::x` is
crates/ferrixd/tests/integration.rs, `upgrade::from_1_0_0::y` is
crates/ferrixd/tests/upgrade.rs (the middle segments are modules), and any
other first segment is the unit tests of crates/ferrixd/src/<file>.rs. The
test exists when its file defines `fn <name>` (or, for a module segment of a
macro-generated test, mentions the module name). A backticked path under
ci/ must exist. Exit status 1 lists what is missing.
"""

import re
import sys
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DOC = REPO / "docs/internals/test-matrix.md"
CRATE = REPO / "crates/ferrixd"



def without_comments(source: str) -> str:
    """Rust source with its comments removed, so a commented-out test does
    not count. String literals are kept whole (a "//" inside one is not a
    comment)."""
    pattern = re.compile(r'"(?:\\.|[^"\\])*"|//[^\n]*|/\*.*?\*/', re.S)
    return pattern.sub(lambda m: m.group(0) if m.group(0).startswith('"') else "", source)

def source_of(first: str) -> Path:
    tests = CRATE / "tests" / f"{first}.rs"
    return tests if tests.exists() else CRATE / "src" / f"{first}.rs"


def main() -> int:
    text = DOC.read_text()
    missing = []
    refs = 0
    for ref in re.findall(r"`([^`]+)`", text):
        if ref.startswith("ci/"):
            refs += 1
            if not (REPO / ref).exists():
                missing.append(f"{ref}: no such file")
            continue
        if not re.fullmatch(r"[a-z0-9_]+(::[a-z0-9_]+)+", ref):
            continue
        refs += 1
        first, *middle, name = ref.split("::")
        path = source_of(first)
        if not path.exists():
            missing.append(f"{ref}: no file {path.relative_to(REPO)}")
            continue
        body = without_comments(path.read_text())
        if not re.search(rf"\bfn {re.escape(name)}\b", body):
            missing.append(f"{ref}: no fn {name} in {path.relative_to(REPO)}")
        for module in middle:
            if not re.search(rf"\b{re.escape(module)}\b", body):
                missing.append(f"{ref}: no module {module} in {path.relative_to(REPO)}")
    if missing:
        print("docs/internals/test-matrix.md names tests that do not exist:")
        for m in missing:
            print("  - " + m)
        return 1
    print(f"test matrix: all {refs} references exist")
    return 0


if __name__ == "__main__":
    sys.exit(main())
