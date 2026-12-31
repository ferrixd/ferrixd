//! Upgrades: databases written by earlier releases open with this one.
//!
//! `tests/fixtures/upgrade/<version>.db` are reference databases, each
//! written by that release (the real binary) through
//! `ci/upgrade/upgrade.py run --reference` — two self-registered accounts
//! (`alice`, `bob`), the registered channel `#upgrade` founded by alice, 20
//! channel messages and one direct message — and saved as the old release
//! left them. Each test copies one, opens it exactly as `ferrixd run` does
//! and checks that nothing was lost. Add a fixture for every release that
//! changes the database (see docs/guide/upgrading.md).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[path = "../src/test_secret.rs"]
mod test_secret;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use test_secret::pw;

use ferrixd::casemap::CaseMapping;
use ferrixd::history::Selector;
use ferrixd::state::{Server, ServerInfo};

const ACCOUNTS: [&str; 2] = ["alice", "bob"];
const CHANNEL: &str = "#upgrade";
const SEEDED: usize = 20;

fn fixture(version: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/upgrade")
        .join(format!("{version}.db"))
}

/// The accounts in every reference database, with their passwords
/// (`fixtures/upgrade/accounts.txt`; `ci/upgrade/upgrade.py` creates them).
fn logins() -> Vec<(String, String)> {
    let list = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/upgrade/accounts.txt"),
    )
    .unwrap();
    let mut logins = Vec::new();
    for line in list.lines() {
        let (name, password) = line.split_once(' ').unwrap();
        logins.push((name.to_owned(), password.to_owned()));
    }
    assert_eq!(logins.len(), ACCOUNTS.len());
    logins
}

/// A private copy of a fixture (the checked-in file is never opened for
/// writing), in a directory that is removed with the returned guard.
fn copy_of(version: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("ferrixd.db");
    std::fs::copy(fixture(version), &db).unwrap();
    (dir, db)
}

fn server() -> Arc<Server> {
    Server::new(ServerInfo {
        name: "upgrade.ferrixd.local".to_owned(),
        sid: "42U".to_owned(),
        network: "upgrade".to_owned(),
        description: "upgrade test".into(),
        icon: None,
        version: "ferrixd-test".to_owned(),
        created: "2026-12-22 00:00:00 UTC".to_owned(),
        casemapping: CaseMapping::Rfc1459,
        chantypes: "#&".to_owned(),
        motd: Vec::new(),
        history_len: 500,
        history_max_targets: 50_000,
        max_channels: 50,
        cloak_key: None,
        sts: None,
    })
}

/// Open `db` with this release, as `ferrixd run` does.
fn open(db: &Path) -> Arc<Server> {
    let server = server();
    ferrixd::backup::attach_persistence(
        &server,
        &ferrixd::config::PersistenceConfig {
            path: db.to_path_buf(),
            load_limit: 5000,
            search: true,
            search_max_results: 100,
            retain_messages: ferrixd::persist::DEFAULT_RETAIN_ROWS,
        },
    )
    .unwrap();
    server
}

fn check_upgrade(version: &str) {
    let (_dir, db) = copy_of(version);
    let server = open(&db);

    // Accounts: both restored, and each logs in with its password.
    for (name, password) in &logins() {
        assert!(
            server.accounts.names().iter().any(|n| n == name),
            "{version}: account {name} not restored"
        );
        server
            .accounts
            .verify_login(name, password)
            .unwrap_or_else(|e| panic!("{version}: {name} cannot log in: {e:?}"));
        assert!(server.accounts.verify_login(name, pw("wrong")).is_err());
    }

    // The registered channel and its founder.
    assert!(
        server
            .registered_channels_snapshot()
            .iter()
            .any(|(name, founder)| name == CHANNEL && founder.eq_ignore_ascii_case("alice")),
        "{version}: {CHANNEL} lost its registration: {:?}",
        server.registered_channels_snapshot()
    );

    // Every seeded channel message, in order, with distinct msgids.
    let folded = server.fold(CHANNEL);
    let messages: Vec<_> = server
        .history
        .latest(&folded, &Selector::Latest, 100, false)
        .into_iter()
        .filter(|m| m.text.starts_with("seed message"))
        .collect();
    let texts: Vec<String> = messages.iter().map(|m| m.text.clone()).collect();
    let want: Vec<String> = (0..SEEDED)
        .map(|i| format!("seed message {i} from {}", ACCOUNTS[i % 2]))
        .collect();
    assert_eq!(texts, want, "{version}: channel history");
    let mut ids: Vec<&str> = messages.iter().map(|m| m.msgid.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), SEEDED, "{version}: msgids must stay unique");
    assert!(
        messages.iter().all(|m| m.account.as_deref().is_some()),
        "{version}: the senders' accounts are kept"
    );

    // Search finds the old messages (a pre-1.4 database is indexed on its
    // first open).
    let index = server.search_index().cloned().expect("search enabled");
    let hits = index
        .search(&ferrixd::search::Query {
            targets: vec![folded.clone()],
            text: Some("seed".to_owned()),
            limit: 100,
            ..ferrixd::search::Query::default()
        })
        .unwrap();
    assert_eq!(hits.len(), SEEDED, "{version}: search over the old history");

    // A newly minted msgid does not collide with an old one.
    let next = server.history.next_msgid();
    assert!(
        !messages.iter().any(|m| m.msgid == next),
        "{version}: msgid {next} reused"
    );

    // The full restore test agrees (integrity, accounts, founders).
    let report = ferrixd::backup::verify(&db, None, false, None).unwrap();
    assert_eq!(report["ok"], true, "{version}: verify: {report:#}");
}

/// Opening twice changes nothing more: the migrations are idempotent.
fn check_reopen(version: &str) {
    let (_dir, db) = copy_of(version);
    let first = open(&db);
    let schema = |db: &Path| -> Vec<String> {
        let c = rusqlite::Connection::open(db).unwrap();
        let mut stmt = c
            .prepare("SELECT type || ' ' || name || ' ' || COALESCE(sql, '') FROM sqlite_master ORDER BY name")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let after_first = schema(&db);
    drop(first);
    let second = open(&db);
    assert_eq!(
        schema(&db),
        after_first,
        "{version}: a second open changed the schema"
    );
    let folded = second.fold(CHANNEL);
    assert_eq!(
        second
            .history
            .latest(&folded, &Selector::Latest, 100, false)
            .iter()
            .filter(|m| m.text.starts_with("seed message"))
            .count(),
        SEEDED
    );
}

macro_rules! upgrade_tests {
    ($($name:ident => $version:literal),* $(,)?) => {$(
        mod $name {
            #[test]
            fn opens_with_everything_kept() {
                super::check_upgrade($version);
            }

            #[test]
            fn reopening_is_idempotent() {
                super::check_reopen($version);
            }
        }
    )*};
}

upgrade_tests! {
    from_1_0_0 => "1.0.0",
    from_1_3_1 => "1.3.1",
    from_1_6_0 => "1.6.0",
    from_1_9_1 => "1.9.1",
    from_1_10_0 => "1.10.0",
    from_1_11_0 => "1.11.0",
    from_1_12_0 => "1.12.0",
    from_1_13_0 => "1.13.0",
    from_1_14_0 => "1.14.0",
    from_1_15_0 => "1.15.0",
    from_1_16_1 => "1.16.1",
    from_1_17_1 => "1.17.1",
}

/// Every fixture in the directory is covered by a test above.
#[test]
fn every_reference_database_is_tested() {
    let listed = [
        "1.0.0", "1.3.1", "1.6.0", "1.9.1", "1.10.0", "1.11.0", "1.12.0", "1.13.0", "1.14.0",
        "1.15.0", "1.16.1", "1.17.1",
    ];
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/upgrade");
    for entry in std::fs::read_dir(dir).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        if let Some(version) = name.strip_suffix(".db") {
            assert!(listed.contains(&version), "fixture {name} has no test");
        }
    }
}

/// Direct messages that 1.0–1.3 filed by nick stay hidden from the accounts
/// (filed by identity since 1.4.0, deliberately not migrated); from 1.4 on
/// they survive the upgrade.
#[test]
fn direct_messages_follow_the_identity_rule() {
    for (version, visible) in [
        ("1.0.0", false),
        ("1.3.1", false),
        ("1.6.0", true),
        ("1.9.1", true),
    ] {
        let (_dir, db) = copy_of(version);
        let server = open(&db);
        let key = ferrixd::history::pair_key("a:alice", "a:bob");
        let found = server
            .history
            .latest(&key, &Selector::Latest, 10, false)
            .iter()
            .any(|m| m.text == "direct seed message");
        assert_eq!(found, visible, "{version}: DM visible to the accounts");
    }
}

/// An upgrade from before 1.4 stopped between creating the search index and
/// filling it (as an earlier release could leave it) is completed on the
/// next start: search finds the old messages again.
#[test]
fn an_interrupted_search_index_migration_is_completed() {
    let (_dir, db) = copy_of("1.3.1");
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch(
            "CREATE VIRTUAL TABLE history_fts USING fts5(
                body, content='history', content_rowid='id',
                tokenize='unicode61 remove_diacritics 2');",
        )
        .unwrap();
    let server = open(&db);
    let folded = server.fold(CHANNEL);
    let hits = server
        .search_index()
        .cloned()
        .unwrap()
        .search(&ferrixd::search::Query {
            targets: vec![folded],
            text: Some("seed".to_owned()),
            limit: 100,
            ..ferrixd::search::Query::default()
        })
        .unwrap();
    assert_eq!(hits.len(), SEEDED);
}
