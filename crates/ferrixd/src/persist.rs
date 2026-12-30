//! SQLite write-behind persistence for message history.
//!
//! Durability is kept off the hot path: [`crate::history::History::record`]
//! enqueues each message to an unbounded channel, and a dedicated OS thread
//! owns the SQLite connection and drains the queue in batched transactions.
//! On startup the most recent messages are loaded back into the in-memory ring.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use tokio::sync::mpsc;
use tracing::warn;

use crate::history::{
    MessageKind, PersistItem, PersistOp, PersistProgress, PersistSink, StoredMessage,
};

/// Rows kept in the database by default (older rows are pruned at startup);
/// `[persistence] retain_messages` overrides it.
pub const DEFAULT_RETAIN_ROWS: u64 = 100_000;
/// Maximum inserts coalesced into a single transaction.
const BATCH: usize = 256;
/// How long one write waits for a lock held by another connection (a
/// registration write, an external `sqlite3` shell, a backup) before failing.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Back-off between retries of a failed batch; the batch is given up on (and
/// counted as failed) only after every step has been tried.
const RETRY_BACKOFF_MS: &[u64] = &[50, 100, 250, 500, 1000, 2000, 4000, 8000];

/// History loaded from disk at startup.
#[derive(Debug)]
pub struct Loaded {
    /// `(folded_target, message)` in chronological order.
    pub messages: Vec<(String, Arc<StoredMessage>)>,
    /// The next msgid counter (one past the highest loaded).
    pub next_id: u64,
}

fn kind_to_i64(kind: MessageKind) -> i64 {
    match kind {
        MessageKind::PrivMsg => 0,
        MessageKind::Notice => 1,
        MessageKind::Join => 2,
        MessageKind::Part => 3,
        MessageKind::Quit => 4,
        MessageKind::Nick => 5,
        MessageKind::Topic => 6,
        MessageKind::Kick => 7,
        MessageKind::Mode => 8,
        MessageKind::Tagmsg => 9,
    }
}

pub(crate) fn kind_from_i64(value: i64) -> MessageKind {
    match value {
        1 => MessageKind::Notice,
        2 => MessageKind::Join,
        3 => MessageKind::Part,
        4 => MessageKind::Quit,
        5 => MessageKind::Nick,
        6 => MessageKind::Topic,
        7 => MessageKind::Kick,
        8 => MessageKind::Mode,
        9 => MessageKind::Tagmsg,
        _ => MessageKind::PrivMsg,
    }
}

/// Open the database, ensure the schema, prune to the default retention,
/// load the most recent `load_limit` messages, and spawn the write-behind
/// writer thread.
pub fn open(path: &str, load_limit: usize) -> Result<(Loaded, PersistSink)> {
    open_with_retention(path, load_limit, Some(DEFAULT_RETAIN_ROWS))
}

/// [`open`], keeping the rows within `retain` ids of the newest at startup
/// (`None` keeps everything).
pub fn open_with_retention(
    path: &str,
    load_limit: usize,
    retain: Option<u64>,
) -> Result<(Loaded, PersistSink)> {
    let connection = Connection::open(path).with_context(|| format!("opening database {path}"))?;
    connection
        .busy_timeout(BUSY_TIMEOUT)
        .context("setting the busy timeout")?;
    connection
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE IF NOT EXISTS history (
                id      INTEGER PRIMARY KEY AUTOINCREMENT,
                folded  TEXT    NOT NULL,
                msgid   TEXT    NOT NULL,
                time_ms INTEGER NOT NULL,
                source  TEXT    NOT NULL,
                account TEXT,
                kind    INTEGER NOT NULL,
                target  TEXT    NOT NULL,
                body    TEXT    NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_history_folded ON history(folded, id);",
        )
        .context("initialising schema")?;
    ensure_history_column(&connection, "withheld_from", "TEXT")
        .context("adding the withheld_from column")?;
    ensure_history_column(&connection, "bot", "INTEGER").context("adding the bot column")?;
    ensure_history_column(&connection, "tags", "TEXT").context("adding the tags column")?;
    ensure_search_index(&connection).context("initialising the search index")?;

    // Bound the table size.
    if let Some(retain) = retain {
        connection
            .execute(
                "DELETE FROM history WHERE id <= (SELECT COALESCE(MAX(id), 0) FROM history) - ?1",
                params![i64::try_from(retain).unwrap_or(i64::MAX)],
            )
            .context("pruning history")?;
    }

    let loaded = load(&connection, load_limit).context("loading history")?;

    let progress = Arc::new(PersistProgress::default());
    let last_row: i64 = connection
        .query_row("SELECT COALESCE(MAX(id), 0) FROM history", [], |row| {
            row.get(0)
        })
        .context("reading the history high-water mark")?;
    progress
        .last_row
        .store(u64::try_from(last_row).unwrap_or(0), Ordering::SeqCst);

    let (tx, rx) = mpsc::unbounded_channel();
    let writer_progress = progress.clone();
    thread::Builder::new()
        .name("ferrixd-persist".to_owned())
        .spawn(move || {
            // Mark the writer as stopped however it ends (a closed queue or a
            // panic), so a drain or backup cannot mistake its silence for
            // "nothing left to write".
            struct Stopped<'a>(&'a PersistProgress);
            impl Drop for Stopped<'_> {
                fn drop(&mut self) {
                    self.0.writer_stopped.store(true, Ordering::SeqCst);
                }
            }
            let _stopped = Stopped(&writer_progress);
            writer_loop(connection, rx, &writer_progress, retain);
        })
        .context("spawning persistence thread")?;

    Ok((loaded, PersistSink::new(tx, progress)))
}

/// A column `history` got after its first version: `withheld_from` (since
/// 1.16), the recipient that had silenced the sender, `bot` (since 1.17),
/// whether a bot sent it, and `tags` (since 1.18), the client-only tags
/// replayed with a message. Nullable, so an older server can go on with the
/// table.
fn ensure_history_column(
    connection: &Connection,
    column: &str,
    kind: &str,
) -> rusqlite::Result<()> {
    let present: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('history') WHERE name = ?1)",
        [column],
        |row| row.get(0),
    )?;
    if !present {
        connection.execute_batch(&format!("ALTER TABLE history ADD COLUMN {column} {kind}"))?;
    }
    Ok(())
}

/// The full-text index behind `SEARCH` (soju.im/search): an external-content
/// FTS5 table over `history.body`, kept in step by triggers, so every write
/// path (store, redaction, pruning, rename) maintains it without extra code.
/// A database from before 1.4 is indexed once, on first open.
///
/// The whole migration is one transaction: a process stopped part-way
/// leaves either no index (built on the next start) or a complete one. An
/// index an interrupted migration of an earlier release left incomplete is
/// rebuilt too: there the table was created and the rebuild never ran, so
/// it indexes nothing, or (once that release started again and its
/// triggers indexed new messages) only the messages stored since.
fn ensure_search_index(connection: &Connection) -> rusqlite::Result<()> {
    let tx = connection.unchecked_transaction()?;
    let existed: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'history_fts')",
        [],
        |row| row.get(0),
    )?;
    tx.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS history_fts USING fts5(
            body, content='history', content_rowid='id',
            tokenize='unicode61 remove_diacritics 2'
         );
         CREATE TRIGGER IF NOT EXISTS history_fts_insert AFTER INSERT ON history BEGIN
            INSERT INTO history_fts(rowid, body) VALUES (new.id, new.body);
         END;
         CREATE TRIGGER IF NOT EXISTS history_fts_delete AFTER DELETE ON history BEGIN
            INSERT INTO history_fts(history_fts, rowid, body) VALUES ('delete', old.id, old.body);
         END;
         CREATE TRIGGER IF NOT EXISTS history_fts_update AFTER UPDATE OF body ON history BEGIN
            INSERT INTO history_fts(history_fts, rowid, body) VALUES ('delete', old.id, old.body);
            INSERT INTO history_fts(rowid, body) VALUES (new.id, new.body);
         END;
         CREATE INDEX IF NOT EXISTS idx_history_time ON history(time_ms);",
    )?;
    // Every indexed row has a `docsize` entry, and pruning removes a row's
    // entry with the row: in a complete index the oldest stored message is
    // indexed. One that never was filled lacks it, whether it indexes
    // nothing or only what was stored since. One lookup, at any size.
    let unfilled: bool = existed
        && tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM history)
                AND NOT EXISTS (SELECT 1 FROM history_fts_docsize
                                WHERE id = (SELECT MIN(id) FROM history))",
            [],
            |row| row.get(0),
        )?;
    if unfilled {
        warn!(
            "the message search index is missing stored messages (an interrupted migration?); rebuilding it"
        );
    }
    if !existed || unfilled {
        tx.execute(
            "INSERT INTO history_fts(history_fts) VALUES ('rebuild')",
            [],
        )?;
    }
    tx.commit()
}

fn load(connection: &Connection, load_limit: usize) -> Result<Loaded> {
    let mut stmt = connection.prepare(
        "SELECT folded, msgid, time_ms, source, account, kind, target, body, withheld_from, bot,
                tags
         FROM history ORDER BY id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map(params![load_limit as i64], |row| {
        let folded: String = row.get(0)?;
        let message = StoredMessage {
            withheld_from: row.get(8)?,
            tags: row.get(10)?,
            bot: row.get::<_, Option<bool>>(9)?.unwrap_or_default(),
            msgid: row.get(1)?,
            time_ms: row.get::<_, i64>(2)? as u64,
            source: row.get(3)?,
            account: row.get(4)?,
            kind: kind_from_i64(row.get(5)?),
            target: row.get(6)?,
            text: row.get(7)?,
        };
        Ok((folded, message))
    })?;

    let mut messages: Vec<(String, Arc<StoredMessage>)> = Vec::new();
    let mut max_counter: u64 = 0;
    for row in rows {
        let (folded, message) = row?;
        // A minted msgid is `<sid>-<hex counter>` (bare hex in old databases);
        // ids from other servers simply fail to parse and are skipped.
        let counter_part = message.msgid.rsplit('-').next().unwrap_or("");
        if let Ok(counter) = u64::from_str_radix(counter_part, 16) {
            max_counter = max_counter.max(counter);
        }
        messages.push((folded, Arc::new(message)));
    }
    messages.reverse(); // oldest-first
    Ok(Loaded {
        messages,
        next_id: max_counter + 1,
    })
}

fn writer_loop(
    connection: Connection,
    mut rx: mpsc::UnboundedReceiver<PersistItem>,
    progress: &PersistProgress,
    retain: Option<u64>,
) {
    let mut pruner = retain.map(Pruner::new);
    // Targets whose last erasure failed: rows of an earlier channel are
    // still stored under them (see `PersistOp::Rename`'s fence).
    let mut stuck: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Renames whose re-key failed (old → new name): the rows are still
    // under the old name but belong to the renamed channel, so an erasure
    // of the old name (a new channel created there) moves them first.
    let mut unmoved: HashMap<String, String> = HashMap::new();
    // Erasures whose batch failed for good, retried until they commit.
    let mut deferred: Vec<DeferredErase> = Vec::new();
    let mut next_retry = std::time::Instant::now();
    'writer: loop {
        // Pruning and index merging run in steps between batches. With no
        // batch waiting they go on by themselves: a server that falls
        // silent must not keep expired rows until its next message.
        let mut next = None;
        if let Some(pruner) = pruner.as_mut().filter(|p| p.step_due()) {
            match rx.try_recv() {
                Ok(item) => next = Some(item),
                Err(mpsc::error::TryRecvError::Disconnected) => break,
                Err(mpsc::error::TryRecvError::Empty) => {
                    pruner.step(&connection, progress.last_row.load(Ordering::SeqCst));
                    continue;
                }
            }
        }
        // While erasures or a failed prune wait, the writer wakes now and
        // then to retry them (an idle queue would otherwise never bring them
        // back).
        let prune_waits = pruner.as_ref().is_some_and(|p| p.retry_at.is_some());
        let first = if next.is_some() {
            next
        } else if deferred.is_empty() && !prune_waits {
            rx.blocking_recv()
        } else {
            loop {
                if pruner.as_ref().is_some_and(Pruner::step_due) {
                    continue 'writer;
                }
                if !deferred.is_empty() && std::time::Instant::now() >= next_retry {
                    retry_deferred(&connection, &mut deferred, &mut stuck, &mut unmoved);
                    next_retry = std::time::Instant::now() + ERASE_RETRY;
                    if deferred.is_empty() && !prune_waits {
                        break rx.blocking_recv();
                    }
                }
                match rx.try_recv() {
                    Ok(item) => break Some(item),
                    Err(mpsc::error::TryRecvError::Disconnected) => break None,
                    Err(mpsc::error::TryRecvError::Empty) => {
                        thread::sleep(Duration::from_millis(250));
                    }
                }
            }
        };
        let Some(first) = first else { break };
        let mut batch = vec![first];
        while batch.len() < BATCH {
            match rx.try_recv() {
                Ok(item) => batch.push(item),
                Err(_) => break,
            }
        }
        let ops = batch
            .iter()
            .filter(|op| !matches!(op, PersistOp::Flush(_)))
            .count() as u64;
        let committed = write_with_retry(&connection, &batch, &unmoved, &deferred, progress);
        settle_deferred(&batch, committed.is_ok(), &mut deferred, progress, &unmoved);
        settle_erasures(&batch, committed.is_ok(), &mut stuck);
        settle_renames(&batch, committed.is_ok(), &mut unmoved);
        match committed {
            Ok(last_row) => {
                if let Some(row) = last_row {
                    progress.last_row.fetch_max(row, Ordering::SeqCst);
                }
                progress.committed.fetch_add(ops, Ordering::SeqCst);
                if let Some(pruner) = pruner.as_mut() {
                    pruner.step(&connection, progress.last_row.load(Ordering::SeqCst));
                }
            }
            Err(err) => {
                warn!(%err, ops, "history persistence write failed; giving up on this batch");
                progress.failed.fetch_add(ops, Ordering::SeqCst);
            }
        }
        // Release any shutdown barrier in this batch only once the rows that
        // preceded it are committed.
        for op in batch {
            if let PersistOp::Flush(ack) = op {
                let _ = ack.send(());
            }
        }
    }
}

/// Rows deleted per pruning step: small enough that a step (with its
/// search-index deletions) never holds up the writer noticeably.
const PRUNE_STEP: i64 = 2000;
/// How far past the retention window the archive may grow before the writer
/// prunes (at most; a tenth of a smaller window), so it prunes in steps
/// rather than after every batch.
const PRUNE_SLACK: u64 = 10_000;

/// Pages of search-index merging per step (one step after a batch, while
/// a merge is due): about 0.1 s of work at most on a heavily pruned index.
const MERGE_PAGES: i64 = 200;

/// Keeps the archive within the retention window while the server runs
/// (the same window `open` prunes to at startup), so it never grows
/// unbounded over a long uptime and a restart has little to delete.
///
/// Deleting a row from the external-content FTS5 index writes a delete
/// marker into a new index segment; FTS5's automatic merging never folds
/// those into the old, large segments, so a continuously pruned index
/// fragments and prefix searches slow down (30 ms instead of 5 ms on a
/// 100,000-row window, see docs/internals/benchmarks.md). Once a quarter of
/// the window has been pruned since the last merge, the writer merges the
/// whole index again, [`MERGE_PAGES`] at a time between its batches, so the
/// work per pruned row stays the same at any window size. A round ends when
/// a step finds nothing to merge, or after about as many pages as the index
/// had when it started: while writes keep arriving each batch adds a small
/// segment, so a merge of everything always finds a little more to do.
#[derive(Debug)]
struct Pruner {
    retain: u64,
    /// Rows at or below this id are known to be gone.
    pruned_through: u64,
    /// Rows below the cutoff may remain (or were not looked for yet): the
    /// next step prunes whatever the slack.
    catching_up: bool,
    /// The last step deleted a full [`PRUNE_STEP`], so another should follow
    /// without waiting for a batch.
    more: bool,
    /// The last step failed (the database was locked, say): when to try
    /// again if no batch does so before.
    retry_at: Option<std::time::Instant>,
    /// How long the next failure waits: doubles from [`PRUNE_RETRY`] to
    /// [`ERASE_RETRY`], and starts over after a step that worked.
    retry_in: Duration,
    /// Rows deleted since the last index merge was started.
    deleted_since_merge: u64,
    /// Merge steps left in the current round (0: no merge in progress).
    merge_steps: u64,
    /// The current round's first step has run.
    merge_started: bool,
}

impl Pruner {
    fn new(retain: u64) -> Self {
        Self {
            retain,
            pruned_through: 0,
            // Check once after the first batch (the startup prune normally
            // left nothing to do).
            catching_up: true,
            more: false,
            retry_at: None,
            retry_in: PRUNE_RETRY,
            deleted_since_merge: 0,
            merge_steps: 0,
            merge_started: false,
        }
    }

    /// Whether a step is due even without a new batch.
    fn step_due(&self) -> bool {
        match self.retry_at {
            Some(at) => std::time::Instant::now() >= at,
            None => self.more || self.merge_steps > 0,
        }
    }

    /// Rows pruned between two index merges: a quarter of the window.
    fn merge_after(&self) -> u64 {
        (self.retain / 4).max(1)
    }

    /// Start a merge round: as many steps as the index has pages, plus one.
    fn start_merge(&mut self, connection: &Connection) {
        let pages: i64 = connection
            .query_row("SELECT COUNT(*) FROM history_fts_data", [], |r| r.get(0))
            .unwrap_or(0);
        self.merge_steps = u64::try_from(pages / MERGE_PAGES).unwrap_or(0) + 1;
        self.merge_started = false;
    }

    /// One step of a due index merge. A step that changes nothing beyond
    /// the command itself means the index is merged. The first step of a
    /// round passes a negative budget, which starts a merge of the
    /// segments there are; the later ones a positive budget, which
    /// continues it (a negative one would start over with the segments
    /// the batches in between added).
    fn merge_step(&mut self, connection: &Connection) {
        let before = connection.total_changes();
        let budget = if self.merge_started {
            MERGE_PAGES
        } else {
            -MERGE_PAGES
        };
        self.merge_started = true;
        match connection.execute(
            "INSERT INTO history_fts(history_fts, rank) VALUES('merge', ?1)",
            params![budget],
        ) {
            Ok(_) if connection.total_changes().saturating_sub(before) <= 1 => {
                self.merge_steps = 0;
            }
            Ok(_) => self.merge_steps = self.merge_steps.saturating_sub(1),
            Err(err) => {
                self.merge_steps = 0;
                warn!(%err, "merging the search index failed; retrying after the next prune");
            }
        }
    }

    /// The slack: a tenth of the window, at most [`PRUNE_SLACK`].
    fn slack(&self) -> u64 {
        (self.retain / 10).clamp(1, PRUNE_SLACK)
    }

    /// After a committed batch, and between batches while
    /// [`Self::step_due`]: once the window has moved `PRUNE_SLACK`
    /// rows past what was pruned (or a previous step was full), delete one
    /// step of the oldest rows. A failure is logged and retried behind the
    /// next batch, or after a while without one.
    fn step(&mut self, connection: &Connection, last_row: u64) {
        if self.merge_steps > 0 {
            self.merge_step(connection);
        }
        self.more = false;
        self.retry_at = None;
        // The window ends at the newest row stored, as at startup: a batch
        // can store rows and then erase them, which leaves the high-water
        // mark above it. (One index lookup.)
        let newest = connection
            .query_row("SELECT COALESCE(MAX(id), 0) FROM history", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_or(last_row, |id| u64::try_from(id).unwrap_or(0));
        let cutoff = newest.saturating_sub(self.retain);
        if cutoff == 0
            || (!self.catching_up && cutoff < self.pruned_through.saturating_add(self.slack()))
        {
            return;
        }
        let cutoff_i = i64::try_from(cutoff).unwrap_or(i64::MAX);
        let deleted = connection.execute(
            "DELETE FROM history WHERE id IN
                (SELECT id FROM history WHERE id <= ?1 ORDER BY id LIMIT ?2)",
            params![cutoff_i, PRUNE_STEP],
        );
        if let Ok(n) = deleted {
            self.retry_in = PRUNE_RETRY;
            self.deleted_since_merge = self.deleted_since_merge.saturating_add(n as u64);
            if self.merge_steps == 0 && self.deleted_since_merge >= self.merge_after() {
                self.deleted_since_merge = 0;
                self.start_merge(connection);
            }
        }
        match deleted {
            Ok(n) if i64::try_from(n).unwrap_or(i64::MAX) >= PRUNE_STEP => {
                self.catching_up = true;
                self.more = true;
            }
            Ok(_) => {
                self.catching_up = false;
                self.pruned_through = cutoff;
            }
            Err(err) => {
                self.catching_up = true;
                self.retry_at = Some(std::time::Instant::now() + self.retry_in);
                warn!(%err, retry_secs = self.retry_in.as_secs(), "pruning old history rows failed; retrying");
                self.retry_in = (self.retry_in * 2).min(ERASE_RETRY);
            }
        }
    }
}

/// How long after a failed prune the first retry comes.
const PRUNE_RETRY: Duration = Duration::from_secs(1);

/// How often an erasure whose batch failed is tried again.
const ERASE_RETRY: Duration = Duration::from_secs(30);

/// An erasure whose batch failed after its retries: the rows of the earlier
/// channel are still stored. Retried until it commits, and only over the
/// rows that were committed before it failed (`id <= upto`; ids are never
/// reused), so it cannot delete what a new channel of the name wrote since.
#[derive(Debug)]
struct DeferredErase {
    folded: String,
    upto: u64,
    /// The fences that wait for it: its own erasure's, and the fence of
    /// each rename that moved its rows to a new name meanwhile. Each is
    /// cleared only if no newer erasure of that name took its place.
    fences: Vec<(crate::history::ErasePending, String, u64)>,
    /// Whether a failed rename *from* this name came before the erasure
    /// (its rows up to `upto` then belong to the renamed channel and move
    /// on); a failed rename made after the erasure leaves the rows up to
    /// `upto` to be deleted, and only later ones move.
    moved_out: bool,
    /// Names whose failed rename *into* this one came before the erasure:
    /// their rows belonged to the erased channel. A failed rename into it
    /// made after the erasure (the destination cleanup of that very
    /// rename, say) moves the renamed channel's backlog, which stays.
    moved_in: Vec<String>,
}

/// Keep the erasures of a failed batch for later; a committed batch makes
/// a deferred erasure of a name it erased itself unneeded, and one of a
/// name it renamed follows the rows to the new name.
fn settle_deferred(
    batch: &[PersistItem],
    committed: bool,
    deferred: &mut Vec<DeferredErase>,
    progress: &PersistProgress,
    unmoved: &HashMap<String, String>,
) {
    // The failed renames as each operation of a failed batch saw them (as
    // `settle_renames` will record them): what came before an erasure.
    let mut seen = if committed {
        HashMap::new()
    } else {
        unmoved.clone()
    };
    // The fences of failed renames that moved rows of an erasure still
    // pending: released by the recovery that finishes both.
    let mut rename_fences = Vec::new();
    for op in batch {
        match op {
            PersistOp::Rename { old, new, fence } if !committed => {
                if let Some((map, seq)) = fence {
                    rename_fences.push((old.clone(), new.clone(), map.clone(), *seq));
                }
                for target in seen.values_mut() {
                    if target == old {
                        new.clone_into(target);
                    }
                }
                seen.insert(old.clone(), new.clone());
            }
            PersistOp::EraseTarget { folded, pending } if !committed => {
                deferred.push(DeferredErase {
                    folded: folded.clone(),
                    upto: progress.last_row.load(Ordering::SeqCst),
                    fences: pending
                        .iter()
                        .map(|(map, seq)| (map.clone(), folded.clone(), *seq))
                        .collect(),
                    moved_out: seen.contains_key(folded),
                    moved_in: seen
                        .iter()
                        .filter(|(_, new)| *new == folded)
                        .map(|(old, _)| old.clone())
                        .collect(),
                });
            }
            PersistOp::EraseTarget { folded, .. } => {
                // The newer erasure removed these rows too: release the
                // fences the deferred one held (a newer mark stays).
                deferred.retain(|d| {
                    if d.folded != *folded {
                        return true;
                    }
                    for (map, name, seq) in &d.fences {
                        crate::history::erase_committed(map, name, *seq);
                    }
                    false
                });
            }
            PersistOp::Rename { old, new, fence } if committed => {
                // A deferred erasure of the destination ran with the rename
                // (see `write_batch`): done, its fences released.
                deferred.retain(|d| {
                    if d.folded != *new {
                        return true;
                    }
                    for (map, name, seq) in &d.fences {
                        crate::history::erase_committed(map, name, *seq);
                    }
                    false
                });
                for d in deferred.iter_mut().filter(|d| d.folded == *old) {
                    new.clone_into(&mut d.folded);
                    // The new name is fenced until the moved rows are gone.
                    if let Some((map, seq)) = fence {
                        d.fences.push((map.clone(), new.clone(), *seq));
                    }
                }
            }
            _ => {}
        }
    }
    // A failed rename's fence rides on the deferred erasure of its source
    // (or else of its destination): `retry_deferred` settles the two, and
    // the re-key between them, in one commit, and releases it only then
    // (by exact sequence, so a newer erasure's mark stays). Without either
    // it stays (fail closed) until an erasure of the new name commits.
    for (old, new, map, seq) in rename_fences {
        let at = deferred
            .iter()
            .position(|d| d.folded == old)
            .or_else(|| deferred.iter().position(|d| d.folded == new));
        if let Some(i) = at {
            deferred[i].fences.push((map, new, seq));
        }
    }
}

/// How long one sweep of deferred erasures may take before the writer
/// returns to its queue (the rest wait for the next sweep), and how long
/// each attempt waits for a lock held by another connection.
const RETRY_SWEEP_BUDGET: Duration = Duration::from_millis(500);
const RETRY_BUSY_TIMEOUT: Duration = Duration::from_millis(100);

/// Try the deferred erasures again, each in its own transaction; one that
/// commits settles like a committed erasure (see [`settle_erasures`]).
/// Each attempt waits only briefly for a lock, and the sweep stops after
/// [`RETRY_SWEEP_BUDGET`], so a busy database cannot hold queued writes
/// and flush barriers back for long; entries not tried (or failed) keep
/// their fences for the next sweep.
fn retry_deferred(
    connection: &Connection,
    deferred: &mut Vec<DeferredErase>,
    stuck: &mut std::collections::HashSet<String>,
    unmoved: &mut HashMap<String, String>,
) {
    let _ = connection.busy_timeout(RETRY_BUSY_TIMEOUT);
    let started = std::time::Instant::now();
    let mut kept = Vec::new();
    let mut queue: std::collections::VecDeque<DeferredErase> = deferred.drain(..).collect();
    while let Some(first) = queue.pop_front() {
        if started.elapsed() >= RETRY_SWEEP_BUDGET {
            kept.push(first);
            continue;
        }
        // Erasures linked by a failed rename (source and destination) are
        // settled together: every cutoff is applied before any row moves,
        // so no retry deletes rows another one just moved to its name.
        let mut group = vec![first];
        loop {
            let linked = queue.iter().position(|e| {
                group.iter().any(|g| {
                    unmoved.get(&g.folded) == Some(&e.folded)
                        || unmoved.get(&e.folded) == Some(&g.folded)
                })
            });
            match linked.and_then(|i| queue.remove(i)) {
                Some(e) => group.push(e),
                None => break,
            }
        }
        let names: Vec<String> = group.iter().map(|g| g.folded.clone()).collect();
        // Renames into a name made after its erasure: their re-key is
        // completed here, never deleted (a source in the group moves by
        // its own range instead).
        let later_in: Vec<Vec<String>> = group
            .iter()
            .map(|g| {
                unmoved
                    .iter()
                    .filter(|(old, new)| {
                        **new == g.folded && !g.moved_in.contains(old) && !names.contains(old)
                    })
                    .map(|(old, _)| old.clone())
                    .collect()
            })
            .collect();
        let targets: Vec<Option<String>> = group
            .iter()
            .map(|g| unmoved.get(&g.folded).cloned())
            .collect();
        let erased = (|| -> rusqlite::Result<()> {
            let tx = connection.unchecked_transaction()?;
            // First every cutoff: what each erased channel left is deleted.
            for (g, target) in group.iter().zip(&targets) {
                let upto = i64::try_from(g.upto).unwrap_or(i64::MAX);
                // Rows up to a rename that came before the erasure belong
                // to the renamed channel: they move below, not deleted.
                if !(target.is_some() && g.moved_out) {
                    tx.execute(
                        "DELETE FROM history WHERE folded = ?1 AND id <= ?2",
                        params![g.folded, upto],
                    )?;
                }
                for old in &g.moved_in {
                    if unmoved.get(old) == Some(&g.folded) {
                        tx.execute(
                            "DELETE FROM history WHERE folded = ?1 AND id <= ?2",
                            params![old, upto],
                        )?;
                    }
                }
            }
            // Then the moves: up to the erasure the rows belong to the
            // renamed channel only if its rename came first; after it,
            // they do anyway.
            for (g, target) in group.iter().zip(&targets) {
                let Some(new) = target else { continue };
                let upto = i64::try_from(g.upto).unwrap_or(i64::MAX);
                let (lo, hi) = if g.moved_out {
                    (i64::MIN, upto)
                } else {
                    (upto, i64::MAX)
                };
                tx.execute(
                    "UPDATE history SET folded = ?2 WHERE folded = ?1 AND id > ?3 AND id <= ?4",
                    params![g.folded, new, lo, hi],
                )?;
            }
            // With the predecessor's rows gone, the renamed channel's
            // backlog takes the name: all in one commit.
            for (g, olds) in group.iter().zip(&later_in) {
                for old in olds {
                    tx.execute(
                        "UPDATE history SET folded = ?2 WHERE folded = ?1",
                        params![old, g.folded],
                    )?;
                }
            }
            tx.commit()
        })();
        match erased {
            Ok(()) => {
                for ((g, target), olds) in group.iter().zip(&targets).zip(&later_in) {
                    stuck.remove(&g.folded);
                    for (pending, name, seq) in &g.fences {
                        crate::history::erase_committed(pending, name, *seq);
                    }
                    if target.is_some() {
                        unmoved.remove(&g.folded);
                    }
                    for old in g.moved_in.iter().chain(olds) {
                        unmoved.remove_entry(old);
                    }
                }
            }
            Err(err) => {
                warn!(%err, targets = ?names, "history erasure still failing; will retry");
                kept.extend(group);
            }
        }
    }
    *deferred = kept;
    let _ = connection.busy_timeout(BUSY_TIMEOUT);
}

/// After a batch commits (or fails), clear the marks of erasures that are
/// done, so SEARCH may read the target again; a failed one stays pending
/// (fail closed). A rename moves rows of an earlier channel whose erasure
/// failed: its new name stays marked until an erasure of it commits.
fn settle_erasures(
    batch: &[PersistItem],
    committed: bool,
    stuck: &mut std::collections::HashSet<String>,
) {
    for op in batch {
        match op {
            PersistOp::EraseTarget { folded, pending } => {
                if committed {
                    stuck.remove(folded);
                    if let Some((pending, seq)) = pending {
                        crate::history::erase_committed(pending, folded, *seq);
                    }
                } else {
                    stuck.insert(folded.clone());
                }
            }
            PersistOp::Rename { old, new, fence } if committed => {
                if stuck.remove(old) {
                    stuck.insert(new.clone());
                } else if let Some((pending, seq)) = fence {
                    crate::history::erase_committed(pending, new, *seq);
                }
            }
            _ => {}
        }
    }
}

/// Track renames whose re-key did not commit (see `writer_loop`): a failed
/// batch leaves its renames pending; a committed one resolves the erasures
/// that moved them and follows later renames of the new name.
fn settle_renames(batch: &[PersistItem], committed: bool, unmoved: &mut HashMap<String, String>) {
    for op in batch {
        match op {
            PersistOp::Rename { old, new, .. } => {
                // Rows left for `old` by an earlier failed rename belong to
                // the channel now named `new`, whether or not this rename
                // committed.
                for target in unmoved.values_mut() {
                    if target == old {
                        new.clone_into(target);
                    }
                }
                if !committed {
                    unmoved.insert(old.clone(), new.clone());
                }
            }
            PersistOp::EraseTarget { folded, .. } if committed => {
                unmoved.remove(folded);
                unmoved.retain(|_, new| new != folded);
            }
            _ => {}
        }
    }
}

/// Commit a batch, retrying with back-off while the database is locked or
/// briefly unavailable. Returns the row id of the last message inserted.
fn write_with_retry(
    connection: &Connection,
    batch: &[PersistItem],
    unmoved: &HashMap<String, String>,
    deferred: &[DeferredErase],
    progress: &PersistProgress,
) -> rusqlite::Result<Option<u64>> {
    let mut attempt = 0;
    loop {
        match write_batch(connection, batch, unmoved, deferred) {
            Ok(row) => {
                progress.retrying.store(false, Ordering::SeqCst);
                return Ok(row);
            }
            Err(err) => {
                let delay = RETRY_BACKOFF_MS
                    .get(attempt)
                    .copied()
                    .filter(|_| is_transient(&err));
                let Some(delay) = delay else {
                    progress.retrying.store(false, Ordering::SeqCst);
                    return Err(err);
                };
                progress.retrying.store(true, Ordering::SeqCst);
                warn!(%err, attempt, retry_in_ms = delay, "history persistence write failed; retrying");
                thread::sleep(Duration::from_millis(delay));
                attempt += 1;
            }
        }
    }
}

/// Errors worth waiting out (another connection holds the lock, or the
/// disk is briefly full or failing); anything else — a corrupt file, a
/// schema problem — fails the same way on every attempt.
fn is_transient(err: &rusqlite::Error) -> bool {
    use rusqlite::ErrorCode;
    matches!(
        err.sqlite_error_code(),
        Some(
            ErrorCode::DatabaseBusy
                | ErrorCode::DatabaseLocked
                | ErrorCode::SystemIoFailure
                | ErrorCode::DiskFull
                | ErrorCode::CannotOpen
        )
    )
}

fn write_batch(
    connection: &Connection,
    batch: &[PersistItem],
    unmoved: &HashMap<String, String>,
    deferred: &[DeferredErase],
) -> rusqlite::Result<Option<u64>> {
    let mut last_row = None;
    // Advanced after each operation, as a committed batch settles it, so a
    // later erasure in the same batch sees what an earlier one resolved
    // (a second erasure of a name is the new lifetime's). Dropped with the
    // transaction; the writer publishes its own copy only after a commit.
    let mut unmoved = unmoved.clone();
    let tx = connection.unchecked_transaction()?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT INTO history
                (folded, msgid, time_ms, source, account, kind, target, body, withheld_from,
                 bot, tags)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        for op in batch {
            match op {
                PersistOp::Store(folded, message) => {
                    insert.execute(params![
                        folded,
                        message.msgid,
                        message.time_ms as i64,
                        message.source,
                        message.account,
                        kind_to_i64(message.kind),
                        message.target,
                        message.text,
                        message.withheld_from,
                        message.bot,
                        message.tags,
                    ])?;
                    last_row = u64::try_from(tx.last_insert_rowid()).ok();
                }
                PersistOp::Delete { folded, msgid } => {
                    // The message, and the lines of the batch it names that
                    // were stored one by one (`<msgid>/<n>`; no other
                    // msgid holds a `/`).
                    let lines = format!("{msgid}/");
                    tx.prepare_cached(
                        "DELETE FROM history WHERE folded = ?1
                         AND (msgid = ?2 OR substr(msgid, 1, ?3) = ?4)",
                    )?
                    .execute(params![
                        folded,
                        msgid,
                        i64::try_from(lines.chars().count()).unwrap_or(i64::MAX),
                        lines
                    ])?;
                    // And its link preview (`StoredMessage::previews`).
                    tx.prepare_cached(
                        "DELETE FROM history WHERE folded = ?1 AND kind = ?2
                         AND instr(';' || body, ';obsidianirc/link-preview-') > 0
                         AND (instr(';' || body || ';', ';+reply=' || ?3 || ';') > 0
                              OR instr(';' || body || ';', ';+draft/reply=' || ?3 || ';') > 0)",
                    )?
                    .execute(params![
                        folded,
                        kind_to_i64(crate::history::MessageKind::Tagmsg),
                        msgid
                    ])?;
                }
                PersistOp::Rename { old, new, .. } => {
                    // A deferred erasure of the destination (its earlier
                    // channel's rows) runs first, in the same commit: once
                    // the backlog moved in, the two can no longer be told
                    // apart (ids are not a boundary for moved rows).
                    for d in deferred.iter().filter(|d| d.folded == *new) {
                        let upto = i64::try_from(d.upto).unwrap_or(i64::MAX);
                        tx.prepare_cached("DELETE FROM history WHERE folded = ?1 AND id <= ?2")?
                            .execute(params![new, upto])?;
                        for gone in d.moved_in.iter().filter(|o| unmoved.get(*o) == Some(new)) {
                            tx.prepare_cached(
                                "DELETE FROM history WHERE folded = ?1 AND id <= ?2",
                            )?
                            .execute(params![gone, upto])?;
                        }
                    }
                    tx.prepare_cached("UPDATE history SET folded = ?2 WHERE folded = ?1")?
                        .execute(params![old, new])?;
                }
                PersistOp::EraseTarget { folded, .. } => {
                    // Rows a failed rename left behind are the renamed
                    // channel's: move them now instead of erasing them.
                    if let Some(new) = unmoved.get(folded) {
                        tx.prepare_cached("UPDATE history SET folded = ?2 WHERE folded = ?1")?
                            .execute(params![folded, new])?;
                    }
                    tx.prepare_cached("DELETE FROM history WHERE folded = ?1")?
                        .execute(params![folded])?;
                    // Rows a failed rename left for this name belong to the
                    // channel being erased, not to a later one of the name:
                    // they go too.
                    for (old, _) in unmoved.iter().filter(|(_, new)| *new == folded) {
                        tx.prepare_cached("DELETE FROM history WHERE folded = ?1")?
                            .execute(params![old])?;
                    }
                }
                PersistOp::EraseAccountDms { account } => {
                    tx.prepare_cached(
                        "DELETE FROM history WHERE lower(account) = lower(?1)
                           AND substr(folded, 1, 4) = '@dm' || char(0)",
                    )?
                    .execute(params![account])?;
                }
                // Acknowledged by the caller after this transaction commits.
                PersistOp::Flush(_) => {}
            }
            settle_renames(std::slice::from_ref(op), true, &mut unmoved);
        }
    }
    tx.commit()?;
    Ok(last_row)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::ErasePending;

    fn erase(map: &ErasePending, folded: &str, seq: u64) -> PersistOp {
        map.insert(folded.to_owned(), seq);
        PersistOp::EraseTarget {
            folded: folded.to_owned(),
            pending: Some((map.clone(), seq)),
        }
    }

    fn rename(map: &ErasePending, old: &str, new: &str, seq: u64) -> PersistOp {
        map.insert(new.to_owned(), seq);
        PersistOp::Rename {
            old: old.to_owned(),
            new: new.to_owned(),
            fence: Some((map.clone(), seq)),
        }
    }

    /// A path for a test's database in a directory of its own, which is
    /// removed when the guard is dropped.
    #[allow(clippy::unwrap_used)]
    fn scratch() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        (dir, path)
    }

    /// A pre-1.4 database (no search index) with three messages.
    #[allow(clippy::unwrap_used)]
    fn pre_search_database() -> (tempfile::TempDir, std::path::PathBuf) {
        let (dir, path) = scratch();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, folded TEXT NOT NULL,
                 msgid TEXT NOT NULL, time_ms INTEGER NOT NULL, source TEXT NOT NULL, account TEXT,
                 kind INTEGER NOT NULL, target TEXT NOT NULL, body TEXT NOT NULL);
                 INSERT INTO history (folded, msgid, time_ms, source, kind, target, body) VALUES
                   ('#a', 'm1', 1, 'x!u@h', 0, '#a', 'needle one'),
                   ('#a', 'm2', 2, 'x!u@h', 0, '#a', 'hay'),
                   ('#a', 'm3', 3, 'x!u@h', 0, '#a', 'needle three');",
            )
            .unwrap();
        (dir, path)
    }

    #[allow(clippy::unwrap_used)]
    fn needles(path: &std::path::Path) -> usize {
        let index = crate::search::SearchIndex::open(path, 10).unwrap();
        index
            .search(&crate::search::Query {
                targets: vec!["#a".to_owned()],
                text: Some("needle".to_owned()),
                limit: 10,
                ..crate::search::Query::default()
            })
            .unwrap()
            .len()
    }

    /// Open the database and close it again. The writer closes it on its own
    /// thread, and locks it for a moment: this waits until that is done.
    #[allow(clippy::unwrap_used)]
    fn start_and_stop(path: &std::path::Path) {
        let (_, sink) = open(&path.display().to_string(), 10).unwrap();
        let progress = sink.progress().clone();
        drop(sink);
        let started = std::time::Instant::now();
        while !progress.writer_stopped.load(Ordering::SeqCst) {
            assert!(started.elapsed() < Duration::from_secs(30), "still open");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn an_old_database_is_indexed_on_first_open() {
        let (_dir, path) = pre_search_database();
        start_and_stop(&path);
        assert_eq!(needles(&path), 2);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn an_index_an_interrupted_migration_left_empty_is_rebuilt() {
        // An earlier release created the index table, then stopped before
        // the rebuild: the table exists, but indexes nothing.
        let (_dir, path) = pre_search_database();
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "ALTER TABLE history ADD COLUMN withheld_from TEXT;
                 ALTER TABLE history ADD COLUMN bot INTEGER;
                 ALTER TABLE history ADD COLUMN tags TEXT;
                 CREATE VIRTUAL TABLE history_fts USING fts5(
                    body, content='history', content_rowid='id',
                    tokenize='unicode61 remove_diacritics 2');",
            )
            .unwrap();
        assert_eq!(needles(&path), 0, "the broken state finds nothing");
        start_and_stop(&path);
        assert_eq!(needles(&path), 2, "the next start repairs the index");
        // A complete index is not rebuilt again (and stays correct).
        start_and_stop(&path);
        assert_eq!(needles(&path), 2);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn an_index_holding_only_later_messages_is_rebuilt() {
        // As above, but that release then started again: it found the
        // table, skipped the rebuild, and its trigger indexed each new
        // message. The older ones stayed unindexed.
        let (_dir, path) = pre_search_database();
        Connection::open(&path)
            .unwrap()
            .execute_batch(
                "ALTER TABLE history ADD COLUMN withheld_from TEXT;
                 ALTER TABLE history ADD COLUMN bot INTEGER;
                 ALTER TABLE history ADD COLUMN tags TEXT;
                 CREATE VIRTUAL TABLE history_fts USING fts5(
                    body, content='history', content_rowid='id',
                    tokenize='unicode61 remove_diacritics 2');
                 CREATE TRIGGER history_fts_insert AFTER INSERT ON history BEGIN
                    INSERT INTO history_fts(rowid, body) VALUES (new.id, new.body);
                 END;
                 INSERT INTO history (folded, msgid, time_ms, source, kind, target, body)
                    VALUES ('#a', 'm4', 4, 'x!u@h', 0, '#a', 'needle four');",
            )
            .unwrap();
        assert_eq!(needles(&path), 1, "only the later message is found");
        start_and_stop(&path);
        assert_eq!(needles(&path), 3, "the next start indexes all of them");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_window_ends_at_the_newest_stored_row_not_the_high_water_mark() {
        // Rows 1-100 are stored; rows up to 200 were written and erased
        // again (the high-water mark is 200). A window of 100 keeps all of
        // 1-100, as the startup prune would.
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 100)
                 INSERT INTO history (id, body) SELECT i, 'x' FROM n;",
            )
            .unwrap();
        let mut pruner = Pruner::new(100);
        pruner.step(&connection, 200);
        let left: i64 = connection
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 100);
        // The window is one of ids: the next row stored (id 201, ids are
        // never reused) ends it at 201, so 1-101 fall out of it.
        connection
            .execute("INSERT INTO history (id, body) VALUES (201, 'y')", [])
            .unwrap();
        pruner.step(&connection, 201);
        let ids: Vec<i64> = connection
            .prepare("SELECT id FROM history")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(ids, vec![201]);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_migration_stopped_part_way_leaves_no_half_index() {
        // The migration is one transaction: a failure inside it (here, the
        // rebuild fails because `history` lacks a column the index reads)
        // rolls back the index table and its triggers.
        let (_dir, path) = scratch();
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY, folded TEXT, time_ms INTEGER);
                 INSERT INTO history (folded, time_ms) VALUES ('#a', 1);",
            )
            .unwrap();
        assert!(ensure_search_index(&connection).is_err());
        let left: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'history_fts%'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            left, 0,
            "nothing of the index survives the failed migration"
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn the_writer_keeps_the_archive_within_the_retention_window() {
        let (_dir, path) = scratch();
        let (_, sink) = open_with_retention(&path.display().to_string(), 10, Some(100)).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for n in 0..500u64 {
            let m = Arc::new(StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: format!("p{n}"),
                time_ms: n,
                source: "a!u@h".to_owned(),
                account: None,
                kind: MessageKind::PrivMsg,
                target: "#a".to_owned(),
                text: format!("line {n}"),
            });
            assert!(sink.send(PersistOp::Store("#a".to_owned(), m)));
            if n % 50 == 49 {
                let (ack, done) = tokio::sync::oneshot::channel();
                assert!(sink.send(PersistOp::Flush(ack)));
                rt.block_on(done).unwrap();
            }
        }
        let c = Connection::open(&path).unwrap();
        let (count, oldest, newest): (i64, i64, String) = c
            .query_row(
                "SELECT COUNT(*), MIN(id), (SELECT msgid FROM history ORDER BY id DESC LIMIT 1) FROM history",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(newest, "p499");
        // At most the window plus its slack (10) and one batch (50).
        assert!((100..=160).contains(&count), "{count} rows kept");
        assert!(oldest > 340, "the oldest rows were pruned: {oldest}");
        // The search index follows (its triggers delete the entries).
        let indexed: i64 = c
            .query_row("SELECT COUNT(*) FROM history_fts_docsize", [], |r| r.get(0))
            .unwrap();
        assert_eq!(indexed, count);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_withheld_message_stays_withheld_after_a_restart() {
        let (_dir, path) = pre_search_database();
        let name = path.display().to_string();
        let (loaded, sink) = open(&name, 10).unwrap();
        assert!(loaded.messages.iter().all(|(_, m)| m.visible_to("a:bob")));
        let m = Arc::new(StoredMessage {
            withheld_from: Some("a:bob".to_owned()),
            tags: None,
            bot: false,
            msgid: "w1".to_owned(),
            time_ms: 9,
            source: "x!u@h".to_owned(),
            account: None,
            kind: MessageKind::PrivMsg,
            target: "bob".to_owned(),
            text: "needle withheld".to_owned(),
        });
        let key = crate::history::pair_key("a:bob", "a:x");
        assert!(sink.send(PersistOp::Store(key.clone(), m)));
        let (ack, done) = tokio::sync::oneshot::channel();
        assert!(sink.send(PersistOp::Flush(ack)));
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(done)
            .unwrap();
        let (loaded, _sink) = open(&name, 10).unwrap();
        let (_, m) = loaded.messages.last().unwrap();
        assert!(!m.visible_to("a:bob"));
        assert!(m.visible_to("a:x"));
        let index = crate::search::SearchIndex::open(&path, 10).unwrap();
        let found = |reader: &str| {
            index
                .search(&crate::search::Query {
                    targets: vec![key.clone()],
                    text: Some("withheld".to_owned()),
                    limit: 5,
                    reader: reader.to_owned(),
                    ..Default::default()
                })
                .unwrap()
                .len()
        };
        assert_eq!((found("a:bob"), found("a:x")), (0, 1));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn expired_rows_are_pruned_without_further_messages() {
        let (_dir, path) = scratch();
        let message = |n: u64| {
            Arc::new(StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: format!("g{n}"),
                time_ms: n,
                source: "a!u@h".to_owned(),
                account: None,
                kind: MessageKind::PrivMsg,
                target: "#a".to_owned(),
                text: format!("line {n}"),
            })
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // The window is large enough that no index merge becomes due, which
        // would keep the writer stepping as well.
        let (_, sink) = open_with_retention(&path.display().to_string(), 10, Some(40_000)).unwrap();
        for n in 0..5000 {
            assert!(sink.send(PersistOp::Store("#a".to_owned(), message(n))));
        }
        let flush = || {
            let (ack, done) = tokio::sync::oneshot::channel();
            assert!(sink.send(PersistOp::Flush(ack)));
            rt.block_on(done).unwrap();
        };
        flush();
        // The ids jump (rows written and erased again use them up), so one
        // more message expires all 5,000 rows: more than two pruning steps.
        let c = Connection::open(&path).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c.execute(
            "UPDATE sqlite_sequence SET seq = 1000000 WHERE name = 'history'",
            [],
        )
        .unwrap();
        assert!(sink.send(PersistOp::Store("#a".to_owned(), message(5000))));
        flush();
        // Then silence.
        let count = || -> i64 {
            c.query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
                .unwrap()
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while count() > 1 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(count(), 1, "only the newest message is in the window");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_failed_prune_is_retried_without_further_messages() {
        let (_dir, path) = scratch();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (_, sink) = open_with_retention(&path.display().to_string(), 10, Some(100)).unwrap();
        let send = |range: std::ops::Range<u64>| {
            for n in range {
                let m = Arc::new(StoredMessage {
                    withheld_from: None,
                    tags: None,
                    bot: false,
                    msgid: format!("r{n}"),
                    time_ms: n,
                    source: "a!u@h".to_owned(),
                    account: None,
                    kind: MessageKind::PrivMsg,
                    target: "#a".to_owned(),
                    text: format!("line {n}"),
                });
                assert!(sink.send(PersistOp::Store("#a".to_owned(), m)));
            }
            let (ack, done) = tokio::sync::oneshot::channel();
            assert!(sink.send(PersistOp::Flush(ack)));
            rt.block_on(done).unwrap();
        };
        send(0..50);
        let c = Connection::open(&path).unwrap();
        c.busy_timeout(Duration::from_secs(5)).unwrap();
        c.execute_batch(
            "CREATE TRIGGER no_prune BEFORE DELETE ON history
             BEGIN SELECT RAISE(ABORT, 'locked, say'); END;",
        )
        .unwrap();
        send(50..300);
        let count = || -> i64 {
            c.query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(count(), 300, "the prune failed");
        // What was in the way goes; no message follows.
        c.execute_batch("DROP TRIGGER no_prune").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while count() > 100 && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(count(), 100);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_pruned_search_index_is_merged_as_it_goes() {
        // Pruning leaves delete markers in new index segments that FTS5's
        // own merging never folds into the old ones; the writer merges the
        // index once a quarter of the window was pruned. Without that, this
        // index grows to several times the blocks of a fresh one.
        let (_dir, path) = scratch();
        let (_, sink) = open_with_retention(&path.display().to_string(), 10, Some(1000)).unwrap();
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        for n in 0..12_000u64 {
            let m = Arc::new(StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: format!("m{n}"),
                time_ms: n,
                source: "a!u@h".to_owned(),
                account: None,
                kind: MessageKind::PrivMsg,
                target: "#a".to_owned(),
                text: format!("word{} common text {}", n % 97, n % 13),
            });
            assert!(sink.send(PersistOp::Store("#a".to_owned(), m)));
            if n % 300 == 299 {
                let (ack, done) = tokio::sync::oneshot::channel();
                assert!(sink.send(PersistOp::Flush(ack)));
                rt.block_on(done).unwrap();
            }
        }
        let (ack, done) = tokio::sync::oneshot::channel();
        assert!(sink.send(PersistOp::Flush(ack)));
        rt.block_on(done).unwrap();
        drop(sink);
        let c = Connection::open(&path).unwrap();
        let blocks = |c: &Connection| -> i64 {
            c.query_row("SELECT COUNT(*) FROM history_fts_data", [], |r| r.get(0))
                .unwrap()
        };
        let kept = blocks(&c);
        c.execute("INSERT INTO history_fts(history_fts) VALUES('rebuild')", [])
            .unwrap();
        let fresh = blocks(&c);
        assert!(
            kept <= fresh * 2,
            "{kept} index blocks, {fresh} when rebuilt"
        );
    }

    #[test]
    fn a_rename_behind_a_committed_erasure_clears_its_fence() {
        let map = ErasePending::default();
        let mut stuck = std::collections::HashSet::new();
        let batch = [erase(&map, "#a", 1), rename(&map, "#a", "#b", 2)];
        settle_erasures(&batch, true, &mut stuck);
        assert!(!map.contains_key("#a"));
        assert!(!map.contains_key("#b"), "the moved name is readable again");
    }

    #[test]
    fn a_rename_behind_a_failed_erasure_keeps_its_fence_until_an_erasure_commits() {
        let map = ErasePending::default();
        let mut stuck = std::collections::HashSet::new();
        settle_erasures(&[erase(&map, "#a", 1)], false, &mut stuck);
        settle_erasures(&[rename(&map, "#a", "#b", 2)], true, &mut stuck);
        assert!(map.contains_key("#b"), "old rows moved under the new name");
        settle_erasures(&[erase(&map, "#b", 3)], true, &mut stuck);
        assert!(!map.contains_key("#b"));
        assert!(stuck.is_empty());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn an_erasure_moves_rows_a_failed_rename_left_behind() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY, folded TEXT, msgid TEXT,
                 time_ms INTEGER, source TEXT, account TEXT, kind INTEGER, target TEXT, body TEXT, withheld_from TEXT, bot INTEGER, tags TEXT);
                 INSERT INTO history (folded, msgid, time_ms, source, kind, target, body)
                 VALUES ('#a', 'm1', 1, 'x', 0, '#a', 'hi');",
            )
            .unwrap();
        let mut unmoved = HashMap::new();
        let rename = PersistOp::Rename {
            old: "#a".to_owned(),
            new: "#b".to_owned(),
            fence: None,
        };
        // The rename's batch failed: its rows are still under #a.
        settle_renames(&[rename], false, &mut unmoved);
        let erase = PersistOp::EraseTarget {
            folded: "#a".to_owned(),
            pending: None,
        };
        write_batch(&connection, std::slice::from_ref(&erase), &unmoved, &[]).unwrap();
        settle_renames(&[erase], true, &mut unmoved);
        let rows = |name: &str| -> i64 {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM history WHERE folded = ?1",
                    [name],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(
            (rows("#a"), rows("#b")),
            (0, 1),
            "the renamed channel keeps its backlog"
        );
        assert!(unmoved.is_empty());
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn erasing_a_rename_target_drops_the_rows_the_rename_left_behind() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY, folded TEXT, msgid TEXT,
                 time_ms INTEGER, source TEXT, account TEXT, kind INTEGER, target TEXT, body TEXT, withheld_from TEXT, bot INTEGER, tags TEXT);
                 INSERT INTO history (folded, msgid, time_ms, source, kind, target, body)
                 VALUES ('#a', 'm1', 1, 'x', 0, '#a', 'hi');",
            )
            .unwrap();
        let mut unmoved = HashMap::new();
        let rename = PersistOp::Rename {
            old: "#a".to_owned(),
            new: "#b".to_owned(),
            fence: None,
        };
        settle_renames(&[rename], false, &mut unmoved);
        // The renamed channel ends; a new #b must not inherit its rows when
        // #a is erased later.
        let erase_b = PersistOp::EraseTarget {
            folded: "#b".to_owned(),
            pending: None,
        };
        write_batch(&connection, std::slice::from_ref(&erase_b), &unmoved, &[]).unwrap();
        settle_renames(&[erase_b], true, &mut unmoved);
        assert!(unmoved.is_empty());
        let erase_a = PersistOp::EraseTarget {
            folded: "#a".to_owned(),
            pending: None,
        };
        write_batch(&connection, std::slice::from_ref(&erase_a), &unmoved, &[]).unwrap();
        let total: i64 = connection
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 0);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_second_erasure_in_one_batch_erases_the_new_lifetime() {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY, folded TEXT, msgid TEXT,
                 time_ms INTEGER, source TEXT, account TEXT, kind INTEGER, target TEXT, body TEXT, withheld_from TEXT, bot INTEGER, tags TEXT);
                 INSERT INTO history (folded, msgid, time_ms, source, kind, target, body)
                 VALUES ('#a', 'm1', 1, 'x', 0, '#a', 'old');",
            )
            .unwrap();
        let mut unmoved = HashMap::new();
        let rename = PersistOp::Rename {
            old: "#a".to_owned(),
            new: "#b".to_owned(),
            fence: None,
        };
        settle_renames(&[rename], false, &mut unmoved);
        let erase = || PersistOp::EraseTarget {
            folded: "#a".to_owned(),
            pending: None,
        };
        let store = PersistOp::Store(
            "#a".to_owned(),
            std::sync::Arc::new(crate::history::StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: "m2".to_owned(),
                time_ms: 2,
                source: "x".to_owned(),
                account: None,
                kind: crate::history::MessageKind::PrivMsg,
                target: "#a".to_owned(),
                text: "new".to_owned(),
            }),
        );
        // The first erasure moves the renamed backlog; the second ends the
        // new #a, whose message must not move to #b.
        write_batch(&connection, &[erase(), store, erase()], &unmoved, &[]).unwrap();
        let rows = |name: &str| -> i64 {
            connection
                .query_row(
                    "SELECT COUNT(*) FROM history WHERE folded = ?1",
                    [name],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!((rows("#a"), rows("#b")), (0, 1));
    }

    #[allow(clippy::unwrap_used)]
    fn history_with(rows: &[(&str, &str)]) -> Connection {
        let connection = Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "CREATE TABLE history (id INTEGER PRIMARY KEY AUTOINCREMENT, folded TEXT, msgid TEXT,
                 time_ms INTEGER, source TEXT, account TEXT, kind INTEGER, target TEXT, body TEXT, withheld_from TEXT, bot INTEGER, tags TEXT);",
            )
            .unwrap();
        for (folded, msgid) in rows {
            connection
                .execute(
                    "INSERT INTO history (folded, msgid, time_ms, source, kind, target, body)
                     VALUES (?1, ?2, 1, 'x', 0, ?1, 'hi')",
                    params![folded, msgid],
                )
                .unwrap();
        }
        connection
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_delete_takes_the_lines_its_batch_stored_one_by_one() {
        let connection = history_with(&[
            ("#a", "B"),
            ("#a", "B/1"),
            ("#a", "B/2c"),
            ("#a", "BX/1"),
            ("#b", "B/1"),
        ]);
        let delete = PersistOp::Delete {
            folded: "#a".to_owned(),
            msgid: "B".to_owned(),
        };
        write_batch(&connection, &[delete], &HashMap::new(), &[]).unwrap();
        let left: Vec<String> = connection
            .prepare("SELECT folded || ' ' || msgid FROM history ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, ["#a BX/1", "#b B/1"]);
    }

    /// On disk and in memory alike.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_delete_takes_the_link_preview_of_the_message() {
        use crate::history::{History, MessageKind, Selector, StoredMessage};
        let title = crate::preview::TITLE_TAG;
        let row = |target: &str, msgid: &str, kind, text: String| {
            let message = StoredMessage {
                withheld_from: None,
                tags: None,
                bot: false,
                msgid: msgid.to_owned(),
                time_ms: 1,
                source: "x".to_owned(),
                account: None,
                kind,
                target: target.to_owned(),
                text,
            };
            (target.to_owned(), Arc::new(message))
        };
        let tags = MessageKind::Tagmsg;
        let rows = [
            row("#a", "B", MessageKind::PrivMsg, "https://a.b/".to_owned()),
            row("#a", "p1", tags, format!("+reply=B;{title}=T")),
            row("#a", "p2", tags, format!("{title}=T;+draft/reply=B")),
            row("#a", "other", tags, format!("+reply=BX;{title}=T")),
            row("#a", "react", tags, "+reply=B;+draft/react=y".to_owned()),
            row(
                "#a",
                "said",
                MessageKind::PrivMsg,
                format!("+reply=B;{title}=T"),
            ),
            row("#b", "there", tags, format!("+reply=B;{title}=T")),
        ];
        let connection = history_with(&[]);
        let history = History::new(100, 100);
        let mut batch = Vec::new();
        for (folded, message) in rows {
            history.record(&folded, message.clone());
            batch.push(PersistOp::Store(folded, message));
        }
        batch.push(PersistOp::Delete {
            folded: "#a".to_owned(),
            msgid: "B".to_owned(),
        });
        write_batch(&connection, &batch, &HashMap::new(), &[]).unwrap();
        let left: Vec<String> = connection
            .prepare("SELECT msgid FROM history ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(left, ["other", "react", "said", "there"]);

        // Only the message itself is named to clients.
        assert_eq!(history.redact_all("#a", "B").len(), 1);
        assert!(history.was_redacted("B") && !history.was_redacted("BX"));
        let left = history.latest("#a", &Selector::Latest, 10, true);
        let left: Vec<&str> = left.iter().map(|m| m.msgid.as_str()).collect();
        assert_eq!(left, ["other", "react", "said"]);
        assert_eq!(history.latest("#b", &Selector::Latest, 10, true).len(), 1);
    }

    #[allow(clippy::unwrap_used)]
    fn count(connection: &Connection, name: &str) -> i64 {
        connection
            .query_row(
                "SELECT COUNT(*) FROM history WHERE folded = ?1",
                [name],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_chain_of_failed_renames_keeps_the_backlog_with_the_last_name() {
        let connection = history_with(&[("#a", "m1")]);
        let mut unmoved = HashMap::new();
        let rename = |old: &str, new: &str| PersistOp::Rename {
            old: old.to_owned(),
            new: new.to_owned(),
            fence: None,
        };
        // #a → #b and then #b → #c both fail: the rows under #a are #c's.
        settle_renames(&[rename("#a", "#b")], false, &mut unmoved);
        settle_renames(&[rename("#b", "#c")], false, &mut unmoved);
        assert_eq!(unmoved.get("#a").map(String::as_str), Some("#c"));
        // A new #a is created: its erasure moves the backlog to #c, not #b.
        let erase = PersistOp::EraseTarget {
            folded: "#a".to_owned(),
            pending: None,
        };
        write_batch(&connection, std::slice::from_ref(&erase), &unmoved, &[]).unwrap();
        assert_eq!(
            (
                count(&connection, "#a"),
                count(&connection, "#b"),
                count(&connection, "#c")
            ),
            (0, 0, 1)
        );
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_failed_erasure_is_retried_without_touching_the_new_lifetime() {
        let connection = history_with(&[("#a", "old")]);
        let progress = PersistProgress::default();
        progress.last_row.store(1, Ordering::SeqCst);
        let pending = ErasePending::default();
        let op = erase(&pending, "#a", 1);
        let (mut deferred, mut stuck, mut unmoved) =
            (Vec::new(), Default::default(), HashMap::new());
        // The erasure's batch failed for good.
        settle_deferred(
            std::slice::from_ref(&op),
            false,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&op), false, &mut stuck);
        assert_eq!(deferred.len(), 1);
        // The new channel writes meanwhile.
        connection
            .execute(
                "INSERT INTO history (folded, msgid, time_ms, source, kind, target, body)
                 VALUES ('#a', 'new', 2, 'x', 0, '#a', 'hi')",
                [],
            )
            .unwrap();
        retry_deferred(&connection, &mut deferred, &mut stuck, &mut unmoved);
        assert!(deferred.is_empty() && stuck.is_empty());
        assert!(!pending.contains_key("#a"), "the fence clears");
        let left: String = connection
            .query_row("SELECT msgid FROM history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, "new");
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_retried_erasure_clears_the_fence_of_a_rename_made_meanwhile() {
        let connection = history_with(&[("#a", "old")]);
        let progress = PersistProgress::default();
        progress.last_row.store(1, Ordering::SeqCst);
        let pending = ErasePending::default();
        let op = erase(&pending, "#a", 1);
        let (mut deferred, mut stuck, mut unmoved) =
            (Vec::new(), Default::default(), HashMap::new());
        settle_deferred(
            std::slice::from_ref(&op),
            false,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&op), false, &mut stuck);
        // A linked server renames #a to #b before the store recovers.
        let moved = rename(&pending, "#a", "#b", 2);
        write_batch(&connection, std::slice::from_ref(&moved), &unmoved, &[]).unwrap();
        settle_deferred(
            std::slice::from_ref(&moved),
            true,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&moved), true, &mut stuck);
        assert!(pending.contains_key("#b"), "fenced while the rows wait");
        retry_deferred(&connection, &mut deferred, &mut stuck, &mut unmoved);
        assert!(deferred.is_empty());
        assert!(pending.is_empty(), "both fences clear: {pending:?}");
        assert_eq!(count(&connection, "#b"), 0);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_newer_erasure_releases_the_fences_of_a_deferred_one() {
        let connection = history_with(&[("#a", "old")]);
        let progress = PersistProgress::default();
        progress.last_row.store(1, Ordering::SeqCst);
        let pending = ErasePending::default();
        let op = erase(&pending, "#a", 1);
        let (mut deferred, mut stuck, unmoved) = (Vec::new(), Default::default(), HashMap::new());
        settle_deferred(
            std::slice::from_ref(&op),
            false,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&op), false, &mut stuck);
        let moved = rename(&pending, "#a", "#b", 2);
        write_batch(&connection, std::slice::from_ref(&moved), &unmoved, &[]).unwrap();
        settle_deferred(
            std::slice::from_ref(&moved),
            true,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&moved), true, &mut stuck);
        // A newer erasure of #a is queued meanwhile; its mark must stay.
        pending.insert("#a".to_owned(), 4);
        // A later erasure of #b commits before the retry.
        let later = erase(&pending, "#b", 3);
        write_batch(&connection, std::slice::from_ref(&later), &unmoved, &[]).unwrap();
        settle_deferred(
            std::slice::from_ref(&later),
            true,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&later), true, &mut stuck);
        assert!(deferred.is_empty());
        assert!(!pending.contains_key("#b"), "no stale fence: {pending:?}");
        assert_eq!(pending.get("#a").map(|v| *v), Some(4), "newer mark kept");
        assert_eq!(count(&connection, "#b"), 0);
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn a_failed_destination_cleanup_never_deletes_the_renamed_backlog() {
        // #b's earlier channel left a row; #a's backlog is renamed onto #b.
        let failed_together = || {
            let connection = history_with(&[("#b", "old"), ("#a", "backlog")]);
            let progress = PersistProgress::default();
            progress.last_row.store(2, Ordering::SeqCst);
            (connection, progress)
        };
        // Cleanup and re-key fail in one batch, then the retry succeeds.
        let (connection, progress) = failed_together();
        let pending = ErasePending::default();
        let batch = [erase(&pending, "#b", 1), rename(&pending, "#a", "#b", 2)];
        let (mut deferred, mut stuck, mut unmoved) =
            (Vec::new(), Default::default(), HashMap::new());
        settle_deferred(&batch, false, &mut deferred, &progress, &unmoved);
        settle_erasures(&batch, false, &mut stuck);
        settle_renames(&batch, false, &mut unmoved);
        retry_deferred(&connection, &mut deferred, &mut stuck, &mut unmoved);
        assert!(deferred.is_empty() && unmoved.is_empty());
        assert_eq!((count(&connection, "#a"), count(&connection, "#b")), (0, 1));
        let kept: String = connection
            .query_row("SELECT msgid FROM history WHERE folded = '#b'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kept, "backlog");
        // The failed rename's fence rode on the cleanup: released with it.
        assert!(!pending.contains_key("#b"));

        // Only the cleanup fails; the re-key commits in a later batch.
        let (connection, progress) = failed_together();
        let pending = ErasePending::default();
        let cleanup = erase(&pending, "#b", 1);
        let (mut deferred, mut stuck, mut unmoved) =
            (Vec::new(), Default::default(), HashMap::new());
        settle_deferred(
            std::slice::from_ref(&cleanup),
            false,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&cleanup), false, &mut stuck);
        let moved = rename(&pending, "#a", "#b", 2);
        write_batch(
            &connection,
            std::slice::from_ref(&moved),
            &unmoved,
            &deferred,
        )
        .unwrap();
        settle_deferred(
            std::slice::from_ref(&moved),
            true,
            &mut deferred,
            &progress,
            &unmoved,
        );
        settle_erasures(std::slice::from_ref(&moved), true, &mut stuck);
        settle_renames(std::slice::from_ref(&moved), true, &mut unmoved);
        assert!(deferred.is_empty(), "the cleanup ran with the rename");
        retry_deferred(&connection, &mut deferred, &mut stuck, &mut unmoved);
        let kept: String = connection
            .query_row("SELECT msgid FROM history WHERE folded = '#b'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!((count(&connection, "#b"), kept.as_str()), (1, "backlog"));
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn linked_retries_apply_every_cutoff_before_moving_rows() {
        // #a's creation erasure failed at row 1; the live #a then wrote
        // row 2. The rename onto #b fails with #b's cleanup (cutoff 2).
        let connection = history_with(&[("#a", "old-a"), ("#a", "live-a")]);
        let progress = PersistProgress::default();
        let pending = ErasePending::default();
        let (mut deferred, mut stuck, mut unmoved) =
            (Vec::new(), Default::default(), HashMap::new());
        progress.last_row.store(1, Ordering::SeqCst);
        let first = [erase(&pending, "#a", 1)];
        settle_deferred(&first, false, &mut deferred, &progress, &unmoved);
        settle_erasures(&first, false, &mut stuck);
        settle_renames(&first, false, &mut unmoved);
        progress.last_row.store(2, Ordering::SeqCst);
        let second = [erase(&pending, "#b", 2), rename(&pending, "#a", "#b", 3)];
        settle_deferred(&second, false, &mut deferred, &progress, &unmoved);
        settle_erasures(&second, false, &mut stuck);
        settle_renames(&second, false, &mut unmoved);
        retry_deferred(&connection, &mut deferred, &mut stuck, &mut unmoved);
        assert!(deferred.is_empty() && unmoved.is_empty());
        // The old #a row is gone; the live one moved with the rename.
        let kept: Vec<(String, String)> = connection
            .prepare("SELECT folded, msgid FROM history ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(kept, [("#b".to_owned(), "live-a".to_owned())]);
        assert!(pending.is_empty(), "every fence released");
    }
}
