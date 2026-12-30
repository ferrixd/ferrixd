//! Server-side message search (`soju.im/search`) over the persisted history,
//! backed by the SQLite FTS5 index maintained in [`crate::persist`].
//!
//! The index is read through its own read-only connection (WAL lets it run
//! beside the write-behind writer). Every query is scoped in SQL to what the
//! caller may see — the channels it is in and its own direct-message
//! conversations — and the search text is turned into quoted FTS5 terms, so
//! user input can never be interpreted as FTS query syntax.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use parking_lot::Mutex;
use rusqlite::{Connection, OpenFlags, params_from_iter, types::Value};

use crate::history::StoredMessage;

/// A search request, already resolved to history keys.
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// Folded history keys to search (channels and/or DM pair keys). Empty
    /// together with `dm_party = None` means "nothing visible".
    pub targets: Vec<String>,
    /// Also search every DM conversation this folded nick is a party of.
    pub dm_party: Option<String>,
    /// Only messages whose sender nick (case-insensitive) is this.
    pub from: Option<String>,
    /// Only messages strictly after this time (epoch ms).
    pub after_ms: Option<u64>,
    /// Only messages strictly before this time (epoch ms).
    pub before_ms: Option<u64>,
    /// Free text; every word must occur (prefix match on the last one).
    pub text: Option<String>,
    /// Maximum results.
    pub limit: usize,
    /// The identity that searches: messages withheld from it (their sender
    /// was silenced) are left out.
    pub reader: String,
}

/// The read side of the search index.
#[derive(Debug)]
pub struct SearchIndex {
    connection: Mutex<Connection>,
    max_results: usize,
}

impl SearchIndex {
    /// Open the history database read-only.
    ///
    /// # Errors
    ///
    /// Returns an error if the database cannot be opened.
    pub fn open(path: &Path, max_results: usize) -> Result<Arc<Self>> {
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {} for search", path.display()))?;
        connection
            .busy_timeout(std::time::Duration::from_millis(250))
            .context("configuring the search connection")?;
        Ok(Arc::new(Self {
            connection: Mutex::new(connection),
            max_results: max_results.max(1),
        }))
    }

    /// The configured result cap.
    #[must_use]
    pub fn max_results(&self) -> usize {
        self.max_results
    }

    /// Run `query`, newest matches first, returned oldest-first.
    ///
    /// # Errors
    ///
    /// Returns an error if the database query fails.
    pub fn search(&self, query: &Query) -> Result<Vec<StoredMessage>> {
        if query.targets.is_empty() && query.dm_party.is_none() {
            return Ok(Vec::new());
        }
        let mut sql = String::from(
            "SELECT h.msgid, h.time_ms, h.source, h.account, h.kind, h.target, h.body, h.bot, \
             h.tags \
             FROM history h",
        );
        let mut args: Vec<Value> = Vec::new();
        let fts = query.text.as_deref().and_then(fts_expression);
        let text_search = fts.is_some();
        if text_search {
            sql.push_str(" JOIN history_fts f ON f.rowid = h.id");
        }
        // Only messages (PRIVMSG = 0, NOTICE = 1), never membership events.
        sql.push_str(" WHERE h.kind IN (0, 1)");
        // End-to-end encrypted bodies are ciphertext: never search results.
        // (Nor what older clients sent as text: a prefix, and no spaces. A
        // text about it has some.)
        sql.push_str(
            " AND substr(h.body, 1, 13) != char(13) || 'ferrix-e2ee:' \
             AND (substr(h.body, 1, 12) != 'ferrix-e2ee:' OR instr(h.body, ' ') > 0)",
        );
        if let Some(expr) = fts {
            sql.push_str(" AND history_fts MATCH ?");
            args.push(Value::Text(expr));
        }

        sql.push_str(" AND h.withheld_from IS NOT ?");
        args.push(Value::Text(query.reader.clone()));

        // Visibility scope.
        let mut scope: Vec<String> = Vec::new();
        if !query.targets.is_empty() {
            let marks = vec!["?"; query.targets.len()].join(", ");
            scope.push(format!("h.folded IN ({marks})"));
            args.extend(query.targets.iter().cloned().map(Value::Text));
        }
        if let Some(me) = &query.dm_party {
            // DM keys are `@dm\0<lo>\0<hi>`. SQLite's text functions stop at
            // NUL, so match byte-exactly as BLOBs: we are `lo` when the key
            // starts with `@dm\0me\0`, `hi` when it is a DM key ending `\0me`.
            let lo = format!("@dm\0{me}\0").into_bytes();
            let hi = format!("\0{me}").into_bytes();
            scope.push(format!(
                "substr(CAST(h.folded AS BLOB), 1, {}) = ? \
                 OR (substr(CAST(h.folded AS BLOB), 1, 4) = ? \
                     AND substr(CAST(h.folded AS BLOB), -{}) = ?)",
                lo.len(),
                hi.len()
            ));
            args.push(Value::Blob(lo));
            args.push(Value::Blob(b"@dm\0".to_vec()));
            args.push(Value::Blob(hi));
        }
        sql.push_str(&format!(" AND ({})", scope.join(" OR ")));

        if let Some(from) = &query.from {
            sql.push_str(
                " AND lower(substr(h.source, 1, instr(h.source || '!', '!') - 1)) = lower(?)",
            );
            args.push(Value::Text(from.clone()));
        }
        if let Some(after) = query.after_ms {
            sql.push_str(" AND h.time_ms > ?");
            args.push(Value::Integer(i64::try_from(after).unwrap_or(i64::MAX)));
        }
        if let Some(before) = query.before_ms {
            sql.push_str(" AND h.time_ms < ?");
            args.push(Value::Integer(i64::try_from(before).unwrap_or(i64::MAX)));
        }
        // Newest first. With a text search, order by the index's own rowid
        // (the same value as `h.id`): FTS5 then walks the match list from
        // its newest end and stops once `LIMIT` rows passed the filters,
        // instead of collecting every match of a common word and sorting
        // them (12× faster for such a word on a 50,000-message archive,
        // growing with the archive; see docs/internals/benchmarks.md).
        sql.push_str(if text_search {
            " ORDER BY f.rowid DESC LIMIT ?"
        } else {
            " ORDER BY h.id DESC LIMIT ?"
        });
        let limit = query.limit.clamp(1, self.max_results);
        args.push(Value::Integer(i64::try_from(limit).unwrap_or(i64::MAX)));

        let connection = self.connection.lock();
        let mut stmt = connection.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args), |row| {
            Ok(StoredMessage {
                withheld_from: None,
                tags: row.get(8)?,
                bot: row.get::<_, Option<bool>>(7)?.unwrap_or_default(),
                msgid: row.get(0)?,
                time_ms: row.get::<_, i64>(1)? as u64,
                source: row.get(2)?,
                account: row.get(3)?,
                kind: crate::persist::kind_from_i64(row.get(4)?),
                target: row.get(5)?,
                text: row.get(6)?,
            })
        })?;
        let mut out: Vec<StoredMessage> = rows.collect::<rusqlite::Result<_>>()?;
        out.reverse();
        Ok(out)
    }
}

/// Turn free text into a safe FTS5 expression: every word becomes a quoted
/// term (embedded quotes doubled), the last one a prefix match, all ANDed.
/// `None` when the text has no words.
#[must_use]
pub fn fts_expression(text: &str) -> Option<String> {
    let words: Vec<&str> = text.split_whitespace().take(16).collect();
    let last = words.len().checked_sub(1)?;
    Some(
        words
            .iter()
            .enumerate()
            .map(|(i, w)| {
                let quoted = format!("\"{}\"", w.replace('"', "\"\""));
                if i == last {
                    format!("{quoted}*")
                } else {
                    quoted
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn user_text_cannot_inject_fts_syntax() {
        assert_eq!(fts_expression("  ").as_deref(), None);
        assert_eq!(fts_expression("rust").as_deref(), Some("\"rust\"*"));
        assert_eq!(
            fts_expression("a OR b\" NEAR(").as_deref(),
            Some("\"a\" \"OR\" \"b\"\"\" \"NEAR(\"*")
        );
    }

    #[tokio::test]
    async fn search_is_scoped_and_ranked() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("search.db");
        let (_, sink) = crate::persist::open(&path.display().to_string(), 10).unwrap();
        let msg = |n: u64, src: &str, target: &str, text: &str| {
            Arc::new(StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: format!("m{n}"),
                time_ms: n,
                source: format!("{src}!u@h"),
                account: None,
                kind: crate::history::MessageKind::PrivMsg,
                target: target.to_owned(),
                text: text.to_owned(),
            })
        };
        let dm = crate::history::pair_key("alice", "bob");
        let other_dm = crate::history::pair_key("carol", "dave");
        for (folded, m) in [
            (
                "#rust".to_owned(),
                msg(1, "alice", "#rust", "borrow checker rocks"),
            ),
            (
                "#rust".to_owned(),
                msg(2, "bob", "#rust", "the borrowck again"),
            ),
            (
                "#secret".to_owned(),
                msg(3, "eve", "#secret", "borrow plans"),
            ),
            (dm.clone(), msg(4, "bob", "alice", "borrow my book?")),
            (other_dm, msg(5, "carol", "dave", "borrow nothing")),
        ] {
            assert!(sink.send(crate::history::PersistOp::Store(folded, m)));
        }
        let (ack, done) = tokio::sync::oneshot::channel();
        assert!(sink.send(crate::history::PersistOp::Flush(ack)));
        done.await.unwrap();

        let index = SearchIndex::open(&path, 50).unwrap();
        let alice = Query {
            targets: vec!["#rust".to_owned()],
            dm_party: Some("alice".to_owned()),
            text: Some("borr".to_owned()),
            limit: 10,
            ..Query::default()
        };
        let hits: Vec<String> = index
            .search(&alice)
            .unwrap()
            .into_iter()
            .map(|m| m.msgid)
            .collect();
        // #secret (not a member) and carol/dave's DM stay invisible.
        assert_eq!(hits, ["m1", "m2", "m4"]);

        let from_bob = Query {
            from: Some("BOB".to_owned()),
            ..alice.clone()
        };
        let hits: Vec<String> = index
            .search(&from_bob)
            .unwrap()
            .into_iter()
            .map(|m| m.msgid)
            .collect();
        assert_eq!(hits, ["m2", "m4"]);

        let window = Query {
            after_ms: Some(1),
            before_ms: Some(4),
            text: None,
            ..alice.clone()
        };
        let hits: Vec<String> = index
            .search(&window)
            .unwrap()
            .into_iter()
            .map(|m| m.msgid)
            .collect();
        assert_eq!(hits, ["m2"]);

        let limited = Query {
            limit: 1,
            ..alice.clone()
        };
        let hits: Vec<String> = index
            .search(&limited)
            .unwrap()
            .into_iter()
            .map(|m| m.msgid)
            .collect();
        assert_eq!(hits, ["m4"], "the newest match wins the limit");

        // Ciphertext is no search result, not by its letters either, nor
        // with no words at all; a text about it is one.
        let value = format!("1:AAEAAhborrow{}", "A".repeat(60));
        let sealed = crate::e2ee::stored_text("", Some(&value));
        for (n, text) in [
            (6, sealed.as_str()),
            (7, "borrow ferrix-e2ee: is what it is called"),
            (8, "ferrix-e2ee: is what older clients put first"),
            (9, "ferrix-e2ee:AAEAAhborrow"),
        ] {
            let m = msg(n, "bob", "#rust", text);
            assert!(sink.send(crate::history::PersistOp::Store("#rust".to_owned(), m)));
        }
        let (ack, done) = tokio::sync::oneshot::channel();
        assert!(sink.send(crate::history::PersistOp::Flush(ack)));
        done.await.unwrap();
        for text in [None, Some("AAEAAhborrow"), Some("ferrix")] {
            let hits = index
                .search(&Query {
                    after_ms: Some(5),
                    text: text.map(str::to_owned),
                    ..alice.clone()
                })
                .unwrap();
            let ids: Vec<&str> = hits.iter().map(|m| m.msgid.as_str()).collect();
            let found: &[&str] = match text {
                Some("AAEAAhborrow") => &[],
                _ => &["m7", "m8"],
            };
            assert_eq!(ids, found, "{text:?}");
        }
    }

    #[tokio::test]
    async fn a_text_search_returns_the_newest_matches_of_its_scope() {
        // Most matches of the word are in another channel, between and after
        // the scope's own: the search must still return the scope's newest
        // matches (it walks the index newest-first and filters).
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let (_, sink) = crate::persist::open(&path.display().to_string(), 10).unwrap();
        let mut quiet = Vec::new();
        for n in 0..600u64 {
            let (folded, text) = if n % 50 == 7 {
                quiet.push(format!("m{n}"));
                ("#quiet", "deploy done")
            } else {
                ("#busy", "deploy again")
            };
            let m = Arc::new(StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: format!("m{n}"),
                time_ms: n,
                source: "a!u@h".to_owned(),
                account: None,
                kind: crate::history::MessageKind::PrivMsg,
                target: folded.to_owned(),
                text: text.to_owned(),
            });
            assert!(sink.send(crate::history::PersistOp::Store(folded.to_owned(), m)));
        }
        let (ack, done) = tokio::sync::oneshot::channel();
        assert!(sink.send(crate::history::PersistOp::Flush(ack)));
        done.await.unwrap();

        let index = SearchIndex::open(&path, 50).unwrap();
        let query = Query {
            targets: vec!["#quiet".to_owned()],
            text: Some("deploy".to_owned()),
            limit: 3,
            ..Query::default()
        };
        let hits: Vec<String> = index
            .search(&query)
            .unwrap()
            .into_iter()
            .map(|m| m.msgid)
            .collect();
        assert_eq!(
            hits,
            quiet[quiet.len() - 3..],
            "the newest three, oldest first"
        );
    }

    #[tokio::test]
    async fn an_erased_target_stays_pending_until_the_deletion_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("erase.db");
        let (_, sink) = crate::persist::open(&path.display().to_string(), 10).unwrap();
        let history = crate::history::History::new(10, 10);
        history.attach_persistence(sink.clone());
        history.erase_target("#old");
        let (ack, done) = tokio::sync::oneshot::channel();
        assert!(sink.send(crate::history::PersistOp::Flush(ack)));
        done.await.unwrap();
        assert!(!history.erase_pending("#old"));
    }

    #[test]
    fn an_erasure_stays_pending_until_its_own_or_a_later_one_commits() {
        // A writer under the test's control: nothing commits on its own.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sink = crate::history::PersistSink::new(tx, std::sync::Arc::default());
        let history = crate::history::History::new(10, 10);
        history.attach_persistence(sink);
        let mut take = || {
            let op = rx.try_recv().unwrap();
            let crate::history::PersistOp::EraseTarget {
                folded,
                pending: Some((pending, seq)),
            } = op
            else {
                unreachable!("expected an erasure");
            };
            (folded, pending, seq)
        };
        history.erase_target("#old");
        assert!(history.erase_pending("#old"), "queued, not committed");
        let (folded, pending, failed) = take();
        // The first erasure fails (never committed); a later one commits and
        // covers it, as its DELETE removes every row of the target...
        history.erase_target("#old");
        let (_, _, second) = take();
        history.erase_target("#old");
        let (_, _, third) = take();
        let _ = failed;
        crate::history::erase_committed(&pending, &folded, second);
        assert!(
            history.erase_pending("#old"),
            "...but not a newer one still queued"
        );
        crate::history::erase_committed(&pending, &folded, third);
        assert!(!history.erase_pending("#old"));
        // Rows whose erasure never committed stay hidden across a rename.
        history.erase_target("#gone");
        let _ = take();
        history.rename_target("#gone", "#new");
        assert!(history.erase_pending("#new"));
    }
}
