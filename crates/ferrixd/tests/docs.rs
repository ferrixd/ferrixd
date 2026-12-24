//! The documentation names what the code has. What the reference lists by hand
//! is compared here, so that an addition cannot be forgotten. (Capabilities
//! and metrics are compared in `cap.rs` and `metrics.rs`.)
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// The source without unit tests, one string per file.
fn sources(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(sources(&path));
        } else if path.extension().is_some_and(|e| e == "rs") {
            let text = std::fs::read_to_string(&path).unwrap();
            let code = text.split("\nmod tests {").next().unwrap_or_default();
            found.push(code.to_owned());
        }
    }
    found
}

/// Every `event` of the log is in the table for operators, and the table
/// names no event that does not exist.
#[test]
fn the_event_table_is_complete() {
    let mut events = BTreeSet::new();
    for code in sources(&root().join("crates/ferrixd/src")) {
        for rest in code.split("event = \"").skip(1) {
            events.insert(rest.split('"').next().unwrap().to_owned());
        }
    }
    assert!(events.len() > 50, "{events:?}");

    let guide = std::fs::read_to_string(root().join("docs/guide/observability.md")).unwrap();
    let documented: BTreeSet<String> = guide
        .lines()
        .skip_while(|line| !line.starts_with("| `event` |"))
        .skip(2)
        .take_while(|line| line.starts_with('|'))
        .flat_map(|row| {
            let names = row.split('|').nth(1).unwrap_or_default();
            names.split('`').skip(1).step_by(2).map(str::to_owned)
        })
        .collect();

    let missing: Vec<_> = events.difference(&documented).collect();
    let unknown: Vec<_> = documented.difference(&events).collect();
    assert!(
        missing.is_empty() && unknown.is_empty(),
        "docs/guide/observability.md: missing {missing:?}, unknown {unknown:?}"
    );
}
