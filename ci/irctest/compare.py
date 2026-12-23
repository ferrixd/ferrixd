#!/usr/bin/env python3
"""Compare an irctest JUnit report with the expected-failures baseline.

    compare.py irctest-results.xml [--out PREFIX] [--server VERSION]
               [--irctest COMMIT] [--setting SETTING] [--selection OPTIONS] [--log COLLECTED.log]

Exit 1 when a test fails that is not listed in expected-failures.txt, or
when no test ran. Tests listed there that now pass are reported so the list
can shrink. `--out` writes the results as PREFIX.json and PREFIX.md; they
are attached to every release. Needs requirements.txt.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from collections import defaultdict
from pathlib import Path

import defusedxml.ElementTree as ET

HERE = Path(__file__).resolve().parent


def outcomes(report: Path) -> dict:
    """Test ids by outcome; skipped ones with the reason irctest gives."""
    out: dict = {"passed": [], "failed": [], "skipped": {}}
    for case in ET.parse(report).getroot().iter("testcase"):
        test_id = f"{case.get('classname')}::{case.get('name')}"
        skipped = case.find("skipped")
        if case.find("failure") is not None or case.find("error") is not None:
            out["failed"].append(test_id)
        elif skipped is not None:
            out["skipped"][test_id] = skipped.get("message") or "no reason given"
        else:
            out["passed"].append(test_id)
    # A test whose teardown fails is reported twice.
    failed = set(out["failed"])
    out["passed"] = sorted(set(out["passed"]) - failed)
    out["failed"] = sorted(failed)
    return out


def deselected(log: str) -> int | None:
    """How many tests the selection left out, from the last line of
    `pytest --collect-only -q`."""
    found = re.findall(r"(\d+) deselected", log)
    return int(found[-1]) if found else None


def baseline(text: str) -> set[str]:
    return {line.strip() for line in text.splitlines() if line.strip() and not line.startswith("#")}


def markdown(result: dict) -> str:
    lines = ["## irctest", ""]
    if result["server"]:
        lines += [f"- Server: `{result['server']}`"]
    if result["setting"]:
        lines += [f"- Setting: `{result['setting']}`"]
    if result["irctest"]:
        commit = result["irctest"]
        lines += [f"- irctest: [`{commit[:12]}`](https://github.com/progval/irctest/tree/{commit})"]
    if result["selection"]:
        lines += [f"- Selection: `{result['selection']}`"]
    deselected = "?" if result["deselected"] is None else str(result["deselected"])
    counts = [str(len(result[outcome])) for outcome in ("passed", "failed", "skipped")] + [deselected]
    lines += [
        "",
        "| Passed | Failed | Skipped | Not selected |",
        "| --- | --- | --- | --- |",
        "| " + " | ".join(counts) + " |",
        "",
    ]
    for title, tests in (
        ("Failed", result["failed"]),
        ("New failures", result["new_failures"]),
        ("Now passing (remove from expected-failures.txt)", result["fixed"]),
    ):
        if tests:
            lines += [f"### {title}", "", *[f"- `{t}`" for t in tests], ""]
    if result["skipped"]:
        reasons = defaultdict(list)
        for test, reason in result["skipped"].items():
            reasons[reason].append(test)
        lines += ["### Skipped", ""]
        for reason, tests in sorted(reasons.items()):
            lines += [f"- {reason} ({len(tests)}):", *[f"  - `{t}`" for t in sorted(tests)]]
        lines += [""]
    return "\n".join(lines)


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("report", type=Path)
    ap.add_argument("--out", type=Path)
    ap.add_argument("--server", default="")
    ap.add_argument("--irctest", default="")
    ap.add_argument("--setting", default="")
    ap.add_argument("--selection", default="")
    ap.add_argument("--log", type=Path)
    args = ap.parse_args()

    expected = baseline((HERE / "expected-failures.txt").read_text())
    result = {"server": args.server, "setting": args.setting}
    result |= {"irctest": args.irctest, "selection": args.selection}
    result["deselected"] = deselected(args.log.read_text(errors="replace")) if args.log else None
    result |= outcomes(args.report)
    result["new_failures"] = sorted(set(result["failed"]) - expected)
    result["fixed"] = sorted(expected & set(result["passed"]))

    text = markdown(result)
    print(text)
    if args.out:
        args.out.with_suffix(".json").write_text(json.dumps(result, indent=2) + "\n")
        args.out.with_suffix(".md").write_text(text)
    if path := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(path, "a", encoding="utf-8") as out:
            out.write(text + "\n")
    if not result["passed"]:
        print("no test passed: did irctest run at all?", file=sys.stderr)
        return 1
    return 1 if result["new_failures"] else 0


if __name__ == "__main__":
    sys.exit(main())
