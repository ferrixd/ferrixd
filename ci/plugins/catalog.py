#!/usr/bin/env python3
"""Check the plugin catalog and keep its documentation page in step.

    catalog.py            check catalog/*.toml and the page (CI)
    catalog.py --write    check, then write the page

Each plugin is one file in catalog/; catalog/README.md explains the fields.
The entries between the two markers in docs/reference/plugin-catalog.md are
made from them. Official plugins are also compared with their manifest and
Cargo.toml in examples/plugins/.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
CATALOG = REPO / "catalog"
EXAMPLES = REPO / "examples/plugins"
PAGE = REPO / "docs/reference/plugin-catalog.md"
ABI = REPO / "docs/public/plugin-abi.json"
BEGIN, END = "<!-- catalog:begin (ci/plugins/catalog.py --write) -->", "<!-- catalog:end -->"

REQUIRED = {
    "name": str, "summary": str, "kind": str, "version": str, "license": str, "maintainer": str, "source": str,
    "abi": int, "ferrixd": str, "capabilities": list, "description": str, "config": str,
}
OPTIONAL = {"revision": str, "tested": str, "language": str, "settings": dict}
VERSION = re.compile(r"\d+\.\d+\.\d+")
# A commit ID (SHA-1 or SHA-256) or a version tag; a branch moves.
REVISION = re.compile(r"[0-9a-f]{40}|[0-9a-f]{64}|v?\d+(\.\d+)+\S*")


def triple(version: str) -> tuple[int, ...]:
    return tuple(int(part) for part in version.split("."))


def check_fields(entry: dict) -> list[str]:
    """Missing, unknown and mistyped fields."""
    problems = [f"`{key}` is missing" for key in REQUIRED if key not in entry]
    known = REQUIRED | OPTIONAL
    for key, value in entry.items():
        if key not in known:
            problems.append(f"unknown field `{key}`")
        elif type(value) is not known[key]:
            problems.append(f"`{key}` has to be a {known[key].__name__}")
    return problems


def check_entry(entry: dict, abi: dict) -> list[str]:
    """What is wrong with the values of a complete entry."""
    return check_values(entry) + check_abi(entry, abi) + check_config(entry) + check_kind(entry)


def check_values(entry: dict) -> list[str]:
    """Names, texts, addresses and version numbers."""
    problems = []
    if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", entry["name"]):
        problems.append("`name` may hold a-z, 0-9 and `-`")
    for key in ("name", "summary", "version", "license", "maintainer", "language"):
        if re.search(r"[|<>\n]", entry.get(key, "")):
            problems.append(f"`{key}` may not hold `|`, `<`, `>` or line breaks")
    if not re.fullmatch(r"https://[^\s()<>|]+", entry["source"]):
        problems.append("`source` has to be an https:// address")
    for key in ("ferrixd", "tested"):
        if key in entry and not VERSION.fullmatch(entry[key]):
            problems.append(f"`{key}` has to be a version like 1.4.0")
    if "```" in entry["config"] or re.search(r"[<>]", re.sub(r"`[^`]*`", "", entry["description"])):
        problems.append("no code fences in `config`, no HTML in `description`")
    return problems


def check_abi(entry: dict, abi: dict) -> list[str]:
    """The ABI, the ferrixd version and the capabilities have to fit together."""
    problems = []
    if entry["abi"] not in abi["supported"]:
        problems.append(f"ABI {entry['abi']} is not one of {abi['supported']}")
    elif VERSION.fullmatch(entry["ferrixd"]) and triple(entry["ferrixd"]) < triple(
        abi["levels"][str(entry["abi"])]["ferrixd"]
    ):
        problems.append(f"ferrixd {entry['ferrixd']} does not provide ABI {entry['abi']}")
    gated = {i["capability"]: i["since"] for i in abi["imports"].values() if "capability" in i}
    for capability in entry["capabilities"]:
        if capability not in gated:
            problems.append(f"unknown capability {capability!r}")
        elif gated[capability] > entry["abi"]:
            problems.append(f"capability {capability!r} needs ABI {gated[capability]}")
    return problems


def check_config(entry: dict) -> list[str]:
    """The example configuration has to grant and set what the entry says."""
    problems = []
    try:
        config = tomllib.loads(entry["config"])
    except tomllib.TOMLDecodeError as exc:
        return [f"`config` is not valid TOML: {exc}"]
    if set(config) != {"plugins"}:
        problems.append("`config` has to hold [plugins…] tables only")
    granted = {c for caps in config.get("plugins", {}).get("grants", {}).values() for c in caps}
    if granted != set(entry["capabilities"]):
        problems.append(f"`config` grants {sorted(granted)}, `capabilities` are {sorted(entry['capabilities'])}")
    used = {key for table in config.get("plugins", {}).get("config", {}).values() for key in table}
    if unknown := used - set(entry.get("settings", {})):
        problems.append(f"`config` uses undocumented settings: {sorted(unknown)}")
    return problems


def check_kind(entry: dict) -> list[str]:
    """What only official or only community plugins need."""
    problems = []
    if entry["kind"] == "community":
        if not REVISION.fullmatch(entry.get("revision", "")):
            problems.append("a community plugin needs `revision`, a commit ID or a version tag")
        if "tested" not in entry:
            problems.append("a community plugin needs `tested`, the ferrixd version it was tried with")
    elif entry["kind"] == "official":
        problems += check_official(entry)
    else:
        problems.append("`kind` is official or community")
    return problems


def check_official(entry: dict) -> list[str]:
    """Compare an official entry with the plugin in this repository."""
    crate = EXAMPLES / entry["name"]
    manifest_path = crate / f"{entry['name']}.plugin.toml"
    if not manifest_path.exists():
        return [f"no {manifest_path.relative_to(REPO)}"]
    manifest = tomllib.loads(manifest_path.read_text())
    package = tomllib.loads((crate / "Cargo.toml").read_text())["package"]
    problems = []
    if not (crate / "README.md").exists():
        problems.append("an official plugin needs a README.md")
    for key in ("name", "version", "abi", "capabilities"):
        if entry[key] != manifest[key]:
            problems.append(f"`{key}` is {entry[key]!r}, the manifest says {manifest[key]!r}")
    for key in ("name", "version", "license"):
        if entry[key] != package[key]:
            problems.append(f"`{key}` is {entry[key]!r}, Cargo.toml says {package[key]!r}")
    if missing := set(manifest.get("config", {})) - set(entry.get("settings", {})):
        problems.append(f"undocumented settings: {sorted(missing)}")
    return problems


def load() -> tuple[list[dict], list[str]]:
    """Every valid entry, and the problems of the others."""
    abi = json.loads(ABI.read_text())
    entries, problems = [], []
    for path in sorted(CATALOG.glob("*.toml")):
        try:
            entry = tomllib.loads(path.read_text())
        except tomllib.TOMLDecodeError as exc:
            problems.append(f"{path.name}: {exc}")
            continue
        found = check_fields(entry) or check_entry(entry, abi)
        if not found and entry["name"] != path.stem:
            found = [f"the file has to be called {entry['name']}.toml"]
        problems += [f"{path.name}: {problem}" for problem in found]
        if not found:
            entries.append(entry)
    listed = {e["name"] for e in entries if e["kind"] == "official"}
    for crate in sorted(p.parent.name for p in EXAMPLES.glob("*/Cargo.toml")):
        if crate != "template" and crate not in listed and not problems:
            problems.append(f"examples/plugins/{crate} is not in the catalog")
    return entries, problems


def render_entry(entry: dict) -> list[str]:
    caps = ", ".join(f"`{c}`" for c in entry["capabilities"]) or "none"
    source = f"[source]({entry['source']})"
    facts = [
        ("Version", entry["version"] + (f" (`{entry['revision'][:12]}`)" if "revision" in entry else "")),
        ("Plugin ABI", str(entry["abi"])),
        ("ferrixd", f"{entry['ferrixd']} or later"),
        ("Tested with", f"ferrixd {entry['tested']}" if "tested" in entry else "every ferrixd release, by CI"),
        ("Grants", caps),
        ("License", entry["license"]),
        ("Maintainer", f"{entry['maintainer']}, {source}"),
    ]
    if "language" in entry:
        facts.append(("Texts in", entry["language"]))
    lines = [f"### {entry['name']}", "", f"{entry['summary']}. {' '.join(entry['description'].split())}", ""]
    lines += ["| | |", "| --- | --- |", *(f"| {key} | {value} |" for key, value in facts), ""]
    lines += ["```toml", entry["config"].strip(), "```", ""]
    if entry.get("settings"):
        lines += ["| Setting | Meaning |", "| --- | --- |"]
        lines += [f"| `{key}` | {value} |" for key, value in entry["settings"].items()] + [""]
    return lines


def render(entries: list[dict]) -> str:
    lines = []
    for kind, title in (("official", "Official plugins"), ("community", "Community plugins")):
        chosen = [e for e in entries if e["kind"] == kind]
        lines += [f"## {title}", ""]
        lines += ["| Plugin | What it does | ABI | ferrixd | Grants |", "| --- | --- | --- | --- | --- |"]
        for e in chosen:
            caps = ", ".join(f"`{c}`" for c in e["capabilities"]) or "none"
            lines.append(f"| [{e['name']}](#{e['name']}) | {e['summary']} | {e['abi']} | ≥ {e['ferrixd']} | {caps} |")
        lines.append("")
        for e in chosen:
            lines += render_entry(e)
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--write", action="store_true", help="write the page")
    args = parser.parse_args()
    entries, problems = load()
    if problems:
        print("\n".join(problems), file=sys.stderr)
        return 1
    page = PAGE.read_text()
    head, rest = page.split(BEGIN, 1)
    tail = rest.split(END, 1)[1]
    wanted = f"{head}{BEGIN}\n\n{render(entries)}\n{END}{tail}"
    if args.write:
        PAGE.write_text(wanted)
    elif page != wanted:
        print(f"{PAGE.relative_to(REPO)} is out of date: run ci/plugins/catalog.py --write", file=sys.stderr)
        return 1
    print(f"catalog: {len(entries)} plugins")
    return 0


if __name__ == "__main__":
    sys.exit(main())
