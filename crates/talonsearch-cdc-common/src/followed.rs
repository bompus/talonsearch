//! Documents that a query makes of rows in several tables. A change in one of the tables names the
//! documents it belongs to, and these are read again with the query. So the database joins the rows, and
//! the order of the changes does not matter.

use crate::{Column, RowLayout, RowReader, SkippedRows};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fmt::{self, Write as _};
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use talonsearch_core::{DocInput, DocRef, TalonEngine};

/// How long to wait for more changes after the first one. A program often changes several rows of a
/// document, which is then read once.
const WAIT_FOR_MORE: Duration = Duration::from_millis(100);
/// How many documents one query reads.
const AT_ONCE: usize = 1_000;
/// When to compare everything again after that has failed.
const TRY_AGAIN_IN: Duration = Duration::from_secs(60);
/// How often to look whether everything has been compared.
const LOOK_EVERY: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    MySql,
}

/// Makes an index equal to all rows of its query, for as long as the gate is open. `false` when it could not
/// for a reason that may go away, and has said so. An error ends the session with the database.
pub type Compare = Arc<dyn Fn(&Gate) -> io::Result<bool> + Send + Sync>;

/// What a comparison passes for each step that changes an index or its files, and never while it waits
/// for the database. Once it is closed, nothing of the old session changes anything any more.
#[derive(Debug, Default)]
pub struct Gate {
    is_closed: Mutex<bool>,
}

impl Gate {
    pub fn pass<T>(&self, step: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
        let is_closed = self.is_closed.lock().unwrap_or_else(PoisonError::into_inner);
        if *is_closed {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "the session has ended"));
        }
        step()
    }

    /// Waits for a step that has begun.
    fn close(&self) {
        *self.is_closed.lock().unwrap_or_else(PoisonError::into_inner) = true;
    }
}

/// A table whose changed rows tell which documents to read again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedTable {
    pub schema: String,
    pub table: String,
    /// The column with the ID of the document that a row belongs to.
    pub column: String,
}

/// The words of a query, in small letters. A name of a table that it reads is among them.
pub fn names(query: &str) -> impl Iterator<Item = String> + '_ {
    query
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

/// What a column of a table is for: the number of the query that follows the table, and the position of the
/// column. A change from before the table had the column comes without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowedColumn {
    pub query: usize,
    pub at: Option<usize>,
}

/// A query, and the tables whose changes tell which of its rows to read again.
pub struct FollowedQuery {
    pub engine: Arc<TalonEngine>,
    pub query: String,
    pub dialect: Dialect,
    pub tables: Vec<FollowedTable>,
    pub compare: Compare,
    pub compare_every: Duration,
    /// When to compare for the first time.
    pub compare_in: Duration,
    /// Counts the rows that the index leaves out.
    pub skipped: SkippedRows,
}

impl fmt::Debug for FollowedQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FollowedQuery").field("tables", &self.tables).finish_non_exhaustive()
    }
}

/// Gets each row of a query, with its columns.
pub type OnRow<'a> = dyn FnMut(&[Column], Vec<Option<String>>) -> io::Result<()> + 'a;

/// The rows of a query with a connection that a follower keeps for it.
pub trait ReadRows {
    /// Waits until queries see every change that was gathered. A server can announce a commit before that.
    fn wait_until_visible(&mut self) -> io::Result<()>;
    fn rows(&mut self, sql: &str, on_row: &mut OnRow<'_>) -> io::Result<()>;
    /// Comes before everything is compared, which reads and writes over a connection of its own, while this
    /// one goes on.
    fn before_compare(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn after_compare(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Comes after each query, before its rows go into the index.
    fn before_write(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Documents by the engine's ID, with the caller's own if that is text.
type Ids = HashMap<u64, String>;

/// Which documents of an index have changed.
#[derive(Debug, Default)]
struct Changed {
    ids: Ids,
    /// It is not known which.
    all: bool,
}

impl Changed {
    fn note(&mut self, engine: &TalonEngine, id: &str) {
        if let Ok(r) = engine.mapper().parse_ref(&Value::from(id)) {
            self.ids.insert(r.id, r.key);
        }
    }

    fn is_empty(&self) -> bool {
        !self.all && self.ids.is_empty()
    }
}

/// Everything being compared, beside the changes that come meanwhile. Reading takes seconds in a large
/// index, for which no single change should wait. The engine keeps the two apart: see `newer_than_sync`.
struct Comparison {
    thread: JoinHandle<io::Result<bool>>,
    gate: Arc<Gate>,
    /// A change asked for it, whose position may be saved only after it.
    is_owed: bool,
    look_at: Instant,
}

impl Drop for Followed {
    fn drop(&mut self) {
        if let Some(c) = &self.comparison {
            c.gate.close();
        }
    }
}

pub(crate) struct Followed {
    pub(crate) engine_idx: usize,
    of: FollowedQuery,
    reader: RowReader,
    /// By the open transaction, and by those before it.
    open: Changed,
    changed: Changed,
    compare_at: Instant,
    comparison: Option<Comparison>,
}

impl fmt::Debug for Followed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Followed").field("of", &self.of).finish_non_exhaustive()
    }
}

/// Outcome of one `Followed::read` pass.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ReadOutcome {
    /// Whether the engine may have received new WAL writes that need fsyncing.
    pub(crate) wrote: bool,
    /// Whether the followed query completed a sync (changed-ID refresh or successful comparison).
    pub(crate) synced: bool,
}

impl Followed {
    pub(crate) fn new(of: FollowedQuery, engine_idx: usize) -> Self {
        Self {
            engine_idx,
            reader: RowReader::for_index(of.engine.mapper(), None),
            open: Changed::default(),
            changed: Changed::default(),
            compare_at: Instant::now() + of.compare_in,
            comparison: None,
            of,
        }
    }

    /// The table matching `key` (`schema.table`), comparing ASCII-case-insensitively when
    /// `ignore_case` is `true` (e.g., MySQL/MariaDB `lower_case_table_names != 0`).
    pub(crate) fn table_matching(&self, key: &str, ignore_case: bool) -> Option<&FollowedTable> {
        self.of.tables.iter().find(|t| {
            let want_len = t.schema.len() + 1 + t.table.len();
            if key.len() != want_len || key.as_bytes().get(t.schema.len()) != Some(&b'.') {
                return false;
            }
            let (s, rest) = key.split_at(t.schema.len());
            let tbl = &rest[1..];
            if ignore_case {
                s.eq_ignore_ascii_case(&t.schema) && tbl.eq_ignore_ascii_case(&t.table)
            } else {
                s == t.schema && tbl == t.table
            }
        })
    }

    /// Notes the value of a followed column in a changed row. One that no document can have as its ID
    /// belongs to none.
    pub(crate) fn note(&mut self, value: &str) {
        self.open.note(&self.of.engine, value);
    }

    pub(crate) fn note_all(&mut self) {
        self.open.all = true;
    }

    pub(crate) fn has_open(&self) -> bool {
        !self.open.is_empty()
    }

    pub(crate) fn forget_open(&mut self) {
        self.open = Changed::default();
    }

    pub(crate) fn commit(&mut self) {
        let open = std::mem::take(&mut self.open);
        if open.all {
            self.compare_at = self.compare_at.min(Instant::now() + WAIT_FOR_MORE);
            self.changed.all = true;
        }
        if self.changed.ids.is_empty() {
            self.changed.ids = open.ids;
        } else {
            self.changed.ids.extend(open.ids);
        }
    }

    /// Whether the index lacks a change that came. No position after it may be saved until then.
    pub(crate) fn is_unread(&self) -> bool {
        self.has_changed() || self.comparison.as_ref().is_some_and(|c| c.is_owed)
    }

    pub(crate) fn has_changed(&self) -> bool {
        !self.changed.is_empty()
    }

    fn wait_for_ids(&self, since: Instant) -> Option<Duration> {
        match self.changed.ids.len() {
            0 => None,
            AT_ONCE.. => Some(Duration::ZERO),
            _ => Some(WAIT_FOR_MORE.saturating_sub(since.elapsed())),
        }
    }

    /// How long until `read`, when the first unread change came at `since`.
    pub(crate) fn wait(&self, since: Option<Instant>) -> Duration {
        let at = self.comparison.as_ref().map_or(self.compare_at, |c| c.look_at);
        let compare = at.saturating_duration_since(Instant::now());
        since.and_then(|at| self.wait_for_ids(at)).map_or(compare, |ids| ids.min(compare))
    }

    /// Reads the changed documents and writes those that differ. When it is time, it has all of them
    /// compared too. After an error the changes are still noted.
    pub(crate) fn read(&mut self, db: &mut dyn ReadRows) -> io::Result<ReadOutcome> {
        let mut out = self.end_comparison(db)?;
        if self.comparison.is_none() && self.compare_at <= Instant::now() {
            self.begin_comparison(db)?;
        }
        let had_ids = !self.changed.ids.is_empty();
        while !self.changed.ids.is_empty() {
            let some: Vec<DocRef> = self
                .changed
                .ids
                .iter()
                .take(AT_ONCE)
                .map(|(&id, key)| DocRef { id, key: key.clone() })
                .collect();
            out.wrote |= self.read_some(&some, db)?;
            if some.len() == self.changed.ids.len() {
                self.changed.ids = Ids::new();
            }
            for r in &some {
                self.changed.ids.remove(&r.id);
            }
        }
        if had_ids && !self.is_unread() {
            out.synced = true;
        }
        Ok(out)
    }

    fn begin_comparison(&mut self, db: &mut dyn ReadRows) -> io::Result<()> {
        db.before_compare()?;
        let gate = Arc::new(Gate::default());
        let (compare, passed) = (Arc::clone(&self.of.compare), Arc::clone(&gate));
        let thread = std::thread::Builder::new().spawn(move || compare(&passed))?;
        let is_owed = std::mem::take(&mut self.changed.all);
        self.comparison =
            Some(Comparison { thread, gate, is_owed, look_at: Instant::now() + LOOK_EVERY });
        Ok(())
    }

    /// Notes the outcome once everything was compared.
    fn end_comparison(&mut self, db: &mut dyn ReadRows) -> io::Result<ReadOutcome> {
        let is_done = |c: &mut Comparison| {
            c.look_at = Instant::now() + LOOK_EVERY;
            c.thread.is_finished()
        };
        let Some(Comparison { thread, is_owed, .. }) = self.comparison.take_if(is_done) else {
            return Ok(ReadOutcome::default());
        };
        let is_equal =
            thread.join().unwrap_or_else(|_| Err(io::Error::other("a comparison crashed")))?;
        db.after_compare()?;
        // What came during it is not in it, and may be what puts right one that failed.
        let is_due = self.changed.all;
        self.changed.all |= is_owed && !is_equal;
        self.compare_at = Instant::now()
            + match (is_equal, is_due) {
                (_, true) => Duration::ZERO,
                (true, false) => self.of.compare_every,
                (false, false) => TRY_AGAIN_IN.min(self.of.compare_every),
            };
        Ok(ReadOutcome { wrote: true, synced: is_equal })
    }

    /// Has everything compared, unless that was tried for the same reason and waits to be tried again.
    fn compare_soon(&mut self) {
        if !self.changed.all {
            self.changed.all = true;
            self.compare_at = Instant::now();
        }
    }

    fn read_some(&mut self, asked: &[DocRef], db: &mut dyn ReadRows) -> io::Result<bool> {
        let mut found: HashMap<u64, DocInput> = HashMap::with_capacity(asked.len());
        let mut layout: Option<RowLayout> = None;
        let ignore_case = self.of.dialect == Dialect::MySql;
        let sql = rows_with_ids(&self.of.query, self.reader.id_name(), asked, self.of.dialect);
        let mut twice: HashMap<u64, String> = HashMap::new();
        let mut left_out: HashMap<u64, DocRef> = HashMap::new();
        db.rows(&sql, &mut |columns, row| {
            let layout = match &layout {
                Some(l) => l,
                None => layout.insert(self.reader.layout("query", columns, ignore_case)?),
            };
            let cell = |i: usize| row.get(i).and_then(|v| v.as_deref()).map(Cow::Borrowed);
            let doc = match self.reader.read_doc(layout, cell) {
                Ok(doc) => doc,
                Err(e) => {
                    self.of.skipped.skip("query", e)?;
                    left_out.extend(self.reader.read_id(layout, cell).ok().map(|r| (r.id, r)));
                    return Ok(());
                }
            };
            if let Some(other) = found.insert(doc.id, doc) {
                twice.insert(other.id, other.key);
            }
            Ok(())
        })?;
        if let Some((id, key)) = twice.iter().next() {
            talonsearch_core::log!(
                "talonsearch: the query returns {} more than once, so its document stays as it was; put the rows of an ID together with GROUP BY",
                DocRef::for_log(*id, key)
            );
            // Which row is right is not known. The index counts as stale until all can be compared.
            self.compare_soon();
        }
        found.retain(|id, _| !twice.contains_key(id));
        // One that is left out is gone, also where the database has its ID in other letters than asked.
        for r in asked {
            left_out.remove(&r.id);
        }
        let asked = &[asked, &left_out.into_values().collect::<Vec<_>>()].concat()[..];
        db.before_write()?;
        let engine = &self.of.engine;
        // Before a look at what the index has, which a comparison may be about to change.
        engine.newer_than_sync(asked.iter().map(|r| r.id).chain(found.keys().copied()));
        let mut gone = Vec::new();
        // Where a document that the index has is damaged, all are written, which makes it whole again.
        let had = engine.get_refs(asked).ok();
        for (i, asked) in asked.iter().enumerate() {
            if twice.contains_key(&asked.id) {
                continue;
            }
            let had = had.as_ref().map(|had| had[i].as_ref());
            // An ID in other letters can be the same one to the database, which returns its own.
            match (found.get(&asked.id), had) {
                (Some(now), Some(Some(had))) if now == had => {
                    found.remove(&asked.id);
                }
                (None, None | Some(Some(_))) => gone.push(asked.clone()),
                _ => {}
            }
        }
        let wrote = !gone.is_empty() || !found.is_empty();
        if !gone.is_empty() {
            engine.delete_refs(&gone)?;
        }
        if !found.is_empty() {
            engine.upsert_batch_live(found.into_values().collect())?;
        }
        Ok(wrote)
    }
}

/// The query for only the rows with some IDs. Databases take the condition inside, down to the table
/// that has the ID, unless the query keeps them from it, as with `LIMIT`.
pub fn rows_with_ids(query: &str, id_name: &str, ids: &[DocRef], dialect: Dialect) -> String {
    let id_name = match dialect {
        Dialect::Postgres => format!("\"{}\"", id_name.replace('"', "\"\"")),
        Dialect::MySql => format!("`{}`", id_name.replace('`', "``")),
    };
    let list: Vec<String> = ids
        .iter()
        .map(|r| if r.key.is_empty() { number(r.id, dialect) } else { text(&r.key, dialect) })
        .collect();
    // On lines of its own, as a query can end in a comment.
    format!(
        "SELECT * FROM (\n{query}\n) AS talonsearch_rows WHERE talonsearch_rows.{id_name} IN ({})",
        list.join(", ")
    )
}

/// A query without the `;` that may end it, which has no place inside another one. Comments after the
/// `;` go too.
pub fn inner_query(query: &str, dialect: Dialect) -> &str {
    let query = query.trim();
    let s = query.as_bytes();
    let is_mysql = dialect == Dialect::MySql;
    // The end of the query's own text, and whether a `;` comes after that.
    let (mut end, mut is_ended) = (0, false);
    let mut i = 0;
    while let Some(&c) = s.get(i) {
        let rest = &s[i..];
        if let Some(len) = comment(rest, is_mysql) {
            i += len;
            continue;
        }
        let len = match c {
            _ if c.is_ascii_whitespace() => {
                i += 1;
                continue;
            }
            b';' => {
                is_ended = true;
                i += 1;
                continue;
            }
            b'\'' | b'"' | b'`' => {
                let is_word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_' || *b >= 0x80;
                let is_escape = i > 0
                    && matches!(s[i - 1], b'e' | b'E')
                    && !s[..i - 1].last().is_some_and(is_word);
                quoted(rest, c, c != b'`' && (is_mysql || (c == b'\'' && is_escape)))
            }
            b'$' if !is_mysql => dollar_quoted(rest),
            _ => 1,
        };
        i += len;
        (end, is_ended) = (i, false);
    }
    if is_ended {
        &query[..end]
    } else {
        query
    }
}

/// The length of the comment that `s` begins with.
fn comment(s: &[u8], is_mysql: bool) -> Option<usize> {
    let is_line = if is_mysql {
        s[0] == b'#' || (s.starts_with(b"--") && s.get(2).is_none_or(|b| *b <= b' '))
    } else {
        s.starts_with(b"--")
    };
    if is_line {
        return Some(s.iter().position(|b| *b == b'\n').unwrap_or(s.len()));
    }
    // MySQL runs what is in `/*! */`, and MariaDB also what is in `/*M! */`.
    let is_run = is_mysql && (s.starts_with(b"/*!") || s.starts_with(b"/*M!"));
    if !s.starts_with(b"/*") || is_run {
        return None;
    }
    let (mut i, mut depth) = (2, 1);
    while depth > 0 && i < s.len() {
        if s[i..].starts_with(b"*/") {
            depth -= 1;
            i += 2;
        } else if !is_mysql && s[i..].starts_with(b"/*") {
            depth += 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    Some(i)
}

/// The length of the text in quotes that `s` begins with. Two quotes in it stand for one.
fn quoted(s: &[u8], quote: u8, has_escapes: bool) -> usize {
    let mut i = 1;
    while i < s.len() {
        match s[i] {
            b'\\' if has_escapes => i += 2,
            b if b == quote && s.get(i + 1) == Some(&quote) => i += 2,
            b if b == quote => return i + 1,
            _ => i += 1,
        }
    }
    s.len()
}

/// The length of the `$tag$text$tag$` that `s` begins with, or 1 when that is something else.
fn dollar_quoted(s: &[u8]) -> usize {
    let is_tag = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_' || *b >= 0x80;
    let tag = 1 + s[1..].iter().take_while(|b| is_tag(b)).count();
    if s.get(tag) != Some(&b'$') || s[1].is_ascii_digit() {
        return 1;
    }
    let tag = &s[..=tag];
    let end = s[tag.len()..].windows(tag.len()).position(|w| w == tag);
    end.map_or(s.len(), |at| at + 2 * tag.len())
}

fn number(n: u64, dialect: Dialect) -> String {
    match dialect {
        // A text without a type, which takes that of the column.
        Dialect::Postgres => format!("'{n}'"),
        Dialect::MySql => n.to_string(),
    }
}

fn text(text: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::Postgres if text.contains('\\') => {
            format!("E'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
        }
        Dialect::Postgres => format!("'{}'", text.replace('\'', "''")),
        Dialect::MySql if text.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => {
            format!("'{text}'")
        }
        // What a backslash means depends on the server's settings.
        Dialect::MySql => {
            let mut out = "_utf8mb4 x'".to_owned();
            for b in text.bytes() {
                let _ = write!(out, "{b:02x}");
            }
            out + "'"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::Targets;
    use crate::ColumnKind;
    use talonsearch_core::IndexSchema;

    /// Answers each query with the documents that `titles` has of the IDs in it.
    struct Fake {
        titles: HashMap<u64, &'static str>,
        /// The query, from 0, that fails.
        fails: Option<usize>,
        asked: Vec<usize>,
    }

    impl ReadRows for Fake {
        fn wait_until_visible(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn rows(&mut self, sql: &str, on_row: &mut OnRow<'_>) -> io::Result<()> {
            let list = sql.rsplit_once('(').unwrap().1.trim_end_matches(')');
            let ids: Vec<u64> =
                list.split(", ").map(|id| id.trim_matches('\'').parse().unwrap()).collect();
            self.asked.push(ids.len());
            if self.fails == Some(self.asked.len() - 1) {
                return Err(io::Error::other("gone"));
            }
            let column = |(name, kind): (&str, _)| Column { name: name.to_owned(), kind };
            let columns = [("id", ColumnKind::Number), ("title", ColumnKind::Text)].map(column);
            for id in ids {
                if let Some(title) = self.titles.get(&id) {
                    on_row(&columns, vec![Some(id.to_string()), Some((*title).to_owned())])?;
                }
            }
            Ok(())
        }
    }

    #[test]
    fn changed_documents_are_read_and_kept_for_later_when_that_fails() {
        let dir = std::env::temp_dir().join(format!("talon_followed_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let mut targets = Targets::new(Vec::new());
        let meta =
            FollowedTable { schema: "s".into(), table: "meta".into(), column: "post_id".into() };
        let compare_in = Duration::from_secs(3600);
        targets.follow_query(FollowedQuery {
            engine: Arc::clone(&engine),
            query: "SELECT id, title FROM posts".into(),
            dialect: Dialect::MySql,
            tables: vec![meta],
            compare: Arc::new(|_| Ok(true)),
            compare_every: compare_in,
            skipped: SkippedRows::default(),
            compare_in,
        });
        let columns = ["meta_id".to_owned(), "POST_ID".to_owned()];
        assert!(targets.is_followed("s.meta") && !targets.is_followed("s.other"));
        let meta = targets.followed_columns("s.meta", &columns, true);
        assert_eq!(meta[0].at, Some(1));
        let note = |t: &mut Targets, column: &[FollowedColumn], id: Option<&str>| {
            t.note_row(column, |_| id.map(|id| Cow::Owned(id.to_owned())));
        };
        let title = |id| engine.get_doc(id).unwrap().map(|d| d.title);

        // What is taken back, and rows that belong to nothing, need no read.
        targets.begin();
        note(&mut targets, &meta, Some("1"));
        assert!(targets.has_pending() && targets.read_in().is_none());
        targets.roll_back();
        for id in [None, Some("-1"), Some("no number")] {
            note(&mut targets, &meta, id);
        }
        assert!(!targets.is_unread() && targets.read_in().unwrap() > WAIT_FOR_MORE);

        // Many at once do not wait for more, and a failure in the second part loses nothing.
        let mut db = Fake { titles: HashMap::new(), fails: Some(1), asked: Vec::new() };
        targets.begin();
        for id in 1..=1_500u64 {
            db.titles.insert(id, "first");
            note(&mut targets, &meta, Some(&id.to_string()));
        }
        targets.commit().unwrap();
        assert_eq!(targets.read_in(), Some(Duration::ZERO));
        assert!(targets.read_followed(&mut db).is_err());
        assert!(targets.is_unread() && targets.is_dirty());
        db.fails = None;
        targets.read_followed(&mut db).unwrap();
        assert_eq!(db.asked, [AT_ONCE, 500, 500]);
        assert!((1..=1_500).all(|id| title(id).as_deref() == Some("first")));
        targets.sync().unwrap();

        // One that did not change is not written again, and one that is gone is deleted.
        note(&mut targets, &meta, Some("7"));
        assert!(targets.read_in().unwrap() <= WAIT_FOR_MORE);
        targets.read_followed(&mut db).unwrap();
        assert!(!targets.is_dirty() && !targets.is_unread());
        db.titles.remove(&7);
        db.titles.insert(8, "second");
        note(&mut targets, &meta, Some("7"));
        note(&mut targets, &meta, Some("8"));
        targets.read_followed(&mut db).unwrap();
        assert_eq!((title(7), title(8).as_deref()), (None, Some("second")));

        // A change from before the table had the column could be of any document.
        let before = targets.followed_columns("s.meta", &columns[..1], true);
        note(&mut targets, &before, None);
        assert!(targets.is_unread());
        std::thread::sleep(WAIT_FOR_MORE);
        targets.read_followed(&mut db).unwrap();
        while targets.is_unread() {
            std::thread::sleep(targets.read_in().unwrap());
            targets.read_followed(&mut db).unwrap();
        }
        drop((targets, engine));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_query_loses_only_the_semicolon_at_its_end() {
        use Dialect::{MySql, Postgres};
        for (query, inner, dialect) in [
            (" SELECT 1 ", "SELECT 1", MySql),
            ("SELECT 1 ;; ", "SELECT 1", MySql),
            ("SELECT 1; -- it's; the end", "SELECT 1", Postgres),
            ("SELECT 1 /* one */\n; # it's", "SELECT 1", MySql),
            ("SELECT 1; /* a /* b */ c */", "SELECT 1", Postgres),
            // Nothing is taken from what has no `;` at its end, nor from two statements.
            ("SELECT 1 -- a;", "SELECT 1 -- a;", Postgres),
            ("SELECT 1; SELECT 2", "SELECT 1; SELECT 2", MySql),
            ("SELECT 5--1", "SELECT 5--1", MySql),
            ("SELECT 1 /*! ;*/", "SELECT 1 /*! ;*/", MySql),
            ("SELECT ';--' ;", "SELECT ';--'", MySql),
            ("SELECT 'it''s; -- ' ;", "SELECT 'it''s; -- '", Postgres),
            (r"SELECT '\'; -- ' ;", r"SELECT '\'; -- '", MySql),
            (r"SELECT '\' ; -- '", r"SELECT '\'", Postgres),
            (r"SELECT E'\'; -- ' ;", r"SELECT E'\'; -- '", Postgres),
            (r"SELECT E'it''s \' ; -- ' ;", r"SELECT E'it''s \' ; -- '", Postgres),
            (r"SELECT E'it''s \' ;' ;", r"SELECT E'it''s \' ;'", Postgres),
            ("SELECT \"a;--\", `b;#` ;", "SELECT \"a;--\", `b;#`", MySql),
            ("SELECT $é$; -- $é$ , $1 ; --", "SELECT $é$; -- $é$ , $1", Postgres),
            ("SELECT a #> b; -- é", "SELECT a #> b", Postgres),
        ] {
            assert_eq!(inner_query(query, dialect), inner, "{query}");
        }
    }

    #[test]
    fn changes_do_not_wait_while_everything_is_compared() {
        let dir =
            std::env::temp_dir().join(format!("talon_followed_beside_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let (began, begins) = std::sync::mpsc::channel();
        let (end, ends) = std::sync::mpsc::channel::<bool>();
        let ends = std::sync::Mutex::new(ends);
        let mut targets = Targets::new(Vec::new());
        targets.follow_query(FollowedQuery {
            engine: Arc::clone(&engine),
            query: "SELECT id, title FROM posts".into(),
            dialect: Dialect::MySql,
            tables: vec![FollowedTable {
                schema: "s".into(),
                table: "posts".into(),
                column: "id".into(),
            }],
            compare: Arc::new(move |_| {
                began.send(()).unwrap();
                Ok(ends.lock().unwrap().recv().unwrap_or(false))
            }),
            compare_every: Duration::from_secs(3600),
            compare_in: Duration::ZERO,
            skipped: SkippedRows::default(),
        });
        let column = targets.followed_columns("s.posts", &["id".to_owned()], true);
        let titles = HashMap::from([(1, "one"), (2, "two")]);
        let mut db = Fake { titles, fails: None, asked: Vec::new() };
        let mut read = |t: &mut Targets| t.read_followed(&mut db).unwrap();
        let title = |id| engine.get_doc(id).unwrap().map(|d| d.title);

        // It is time to compare, which holds up neither a change nor its position.
        read(&mut targets);
        begins.recv().unwrap();
        std::thread::sleep(targets.read_in().unwrap());
        assert_eq!(targets.read_in(), Some(Duration::ZERO));
        targets.note_row(&column, |_| Some(Cow::Borrowed("1")));
        read(&mut targets);
        assert_eq!(title(1).as_deref(), Some("one"));
        assert!(!targets.is_unread());

        // What comes meanwhile and asks for all is not in the reading that has begun.
        targets.note_all(0);
        assert!(targets.is_unread());
        end.send(true).unwrap();
        while begins.try_recv().is_err() {
            std::thread::sleep(targets.read_in().unwrap());
            read(&mut targets);
        }
        // Its position waits for the end of the second one, and other changes do not.
        targets.note_row(&column, |_| Some(Cow::Borrowed("2")));
        read(&mut targets);
        assert!(targets.is_unread() && title(2).as_deref() == Some("two"));
        end.send(true).unwrap();
        while targets.is_unread() {
            std::thread::sleep(targets.read_in().unwrap());
            read(&mut targets);
        }
        assert!(targets.read_in().unwrap() > Duration::from_secs(3000));

        // One that fails is still owed, and tried again later, or at once when more has come.
        targets.note_all(0);
        std::thread::sleep(WAIT_FOR_MORE);
        read(&mut targets);
        begins.recv().unwrap();
        targets.note_all(0);
        end.send(false).unwrap();
        while begins.try_recv().is_err() {
            std::thread::sleep(targets.read_in().unwrap().min(LOOK_EVERY));
            read(&mut targets);
        }
        end.send(true).unwrap();
        while targets.is_unread() {
            std::thread::sleep(targets.read_in().unwrap());
            read(&mut targets);
        }
        targets.note_all(0);
        std::thread::sleep(WAIT_FOR_MORE);
        read(&mut targets);
        begins.recv().unwrap();
        end.send(false).unwrap();
        while targets.read_in().unwrap() <= LOOK_EVERY {
            std::thread::sleep(targets.read_in().unwrap());
            read(&mut targets);
        }
        assert!(targets.is_unread() && targets.read_in().unwrap() <= TRY_AGAIN_IN);
        drop((targets, engine));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_document_is_written_again_or_deleted() {
        for texts in [false, true] {
            let name = format!("talon_followed_damaged_{texts}_{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            let id = if texts { "text_id" } else { "id" };
            let fields = serde_json::json!({ "id": id, "title": "title" });
            let schema = serde_json::from_value(serde_json::json!({ "fields": fields })).unwrap();
            let engine = TalonEngine::create_empty(&dir, schema).unwrap();
            let make = |id: u64| serde_json::json!({ "id": id.to_string(), "title": "first" });
            let docs = engine.mapper().docs_from_value((1..=8).map(make).collect()).unwrap();
            engine.upsert(docs).unwrap();
            engine.flush_l0(1).unwrap();
            drop(engine);
            // The eight are packed as one, so none of them can be read.
            for entry in std::fs::read_dir(&dir).unwrap() {
                let stored = entry.unwrap().path().join("docstore.bin");
                if let Ok(mut bytes) = std::fs::read(&stored) {
                    bytes.iter_mut().skip(8).for_each(|b| *b = 0xff);
                    std::fs::write(&stored, bytes).unwrap();
                }
            }
            let engine = Arc::new(TalonEngine::open(&dir).unwrap());
            let id = |n: u64| engine.mapper().parse_ref(&Value::from(n.to_string())).unwrap().id;
            let title = |n| engine.get_doc(id(n)).map(|d| d.map(|d| d.title));
            assert!((1..=8).all(|n| title(n).is_err()));

            let mut targets = Targets::new(Vec::new());
            targets.follow_query(FollowedQuery {
                engine: Arc::clone(&engine),
                query: "SELECT id, title FROM posts".into(),
                dialect: Dialect::MySql,
                tables: vec![FollowedTable {
                    schema: "s".into(),
                    table: "posts".into(),
                    column: "id".into(),
                }],
                compare: Arc::new(|_| Ok(true)),
                compare_every: Duration::from_secs(3600),
                compare_in: Duration::from_secs(3600),
                skipped: SkippedRows::default(),
            });
            let column = targets.followed_columns("s.posts", &["id".to_owned()], true);
            // The database no longer has 2, and never had 9.
            for n in ["1", "2", "9"] {
                targets.note_row(&column, |_| Some(Cow::Borrowed(n)));
            }
            let titles = HashMap::from([(1, "second")]);
            let mut db = Fake { titles, fails: None, asked: Vec::new() };
            targets.read_followed(&mut db).unwrap();
            assert_eq!(title(1).unwrap().as_deref(), Some("second"), "texts: {texts}");
            assert_eq!((title(2).unwrap(), title(9).unwrap()), (None, None));
            // Nobody asked for the others, which stay as they are.
            assert!(title(3).is_err());
            drop((targets, engine));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn a_row_that_is_left_out_takes_its_document_in_the_letters_of_the_database() {
        /// Finds `ABC` by any letters, in a row that has no date.
        struct AnyCase;
        impl ReadRows for AnyCase {
            fn wait_until_visible(&mut self) -> io::Result<()> {
                Ok(())
            }

            fn rows(&mut self, _: &str, on_row: &mut OnRow<'_>) -> io::Result<()> {
                let columns = ["id", "title", "sold"]
                    .map(|name| Column { name: name.to_owned(), kind: ColumnKind::Text });
                on_row(&columns, ["ABC", "Lamp", "soon"].map(|v| Some(v.to_owned())).to_vec())
            }
        }

        let dir = std::env::temp_dir().join(format!("talon_followed_case_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = serde_json::json!({
            "fields": { "id": "text_id", "title": "title", "sold": "date" },
        });
        let schema = serde_json::from_value(schema).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let doc = |id| serde_json::json!({ "id": id, "title": "Lamp", "sold": "2026-01-02" });
        let docs = engine.mapper().docs_from_value([doc("ABC"), doc("other")].into()).unwrap();
        engine.upsert(docs).unwrap();
        let skipped = SkippedRows::default();
        let mut targets = Targets::new(Vec::new());
        targets.follow_query(FollowedQuery {
            engine: Arc::clone(&engine),
            query: "SELECT id, title, sold FROM parents JOIN children".into(),
            dialect: Dialect::MySql,
            tables: vec![FollowedTable {
                schema: "s".into(),
                table: "children".into(),
                column: "parent".into(),
            }],
            compare: Arc::new(|_| Ok(true)),
            compare_every: Duration::from_secs(3600),
            compare_in: Duration::from_secs(3600),
            skipped: skipped.clone(),
        });
        let column = targets.followed_columns("s.children", &["parent".to_owned()], true);
        targets.note_row(&column, |_| Some(Cow::Borrowed("abc")));
        targets.read_followed(&mut AnyCase).unwrap();
        let has = |id: &str| {
            let id = engine.mapper().parse_ref(&Value::from(id)).unwrap().id;
            engine.get_doc(id).unwrap().is_some()
        };
        assert_eq!((has("ABC"), has("other"), skipped.count()), (false, true, 1));
        drop((targets, engine));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ids_of_any_text_stay_texts() {
        let ids = [
            DocRef { id: 1, key: "a-1".into() },
            DocRef { id: 2, key: "it's \\".into() },
            DocRef { id: 7, key: String::new() },
        ];
        let sql = rows_with_ids("SELECT 1 -- x", "my\"id", &ids, Dialect::Postgres);
        assert_eq!(
            sql,
            "SELECT * FROM (\nSELECT 1 -- x\n) AS talonsearch_rows WHERE talonsearch_rows.\"my\"\"id\" IN ('a-1', E'it''s \\\\', '7')"
        );
        let sql = rows_with_ids("SELECT 1", "my`id", &ids, Dialect::MySql);
        assert!(sql.ends_with("talonsearch_rows.`my``id` IN ('a-1', _utf8mb4 x'69742773205c', 7)"));
    }
}
