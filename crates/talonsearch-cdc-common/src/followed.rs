//! Documents that a query makes of rows in several tables. A change in one of the tables names the
//! documents it belongs to, and these are read again with the query. So the database joins the rows, and
//! the order of the changes does not matter.

use crate::{Column, RowLayout, RowReader};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use talonsearch_core::{DocInput, DocRef, TalonEngine};

/// How long to wait for more changes after the first one. A program often changes several rows of a
/// document, which is then read once.
const WAIT_FOR_MORE: Duration = Duration::from_millis(100);
/// How many documents one query reads.
const AT_ONCE: usize = 1_000;
/// When to compare everything again after that has failed.
const TRY_AGAIN_IN: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Postgres,
    MySql,
}

/// Makes an index equal to all rows of its query. `false` when it could not for a reason that may go
/// away, and has said so. An error ends the session with the database.
pub type Compare = Box<dyn Fn() -> io::Result<bool> + Send>;

/// A table whose changed rows tell which documents to read again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FollowedTable {
    pub schema: String,
    pub table: String,
    /// The columns with the ID of a document that a row belongs to, or with what `lookup` needs.
    pub columns: Vec<String>,
    /// A query for the IDs of the documents, when no column has them. `{ids}` in it stands for the values
    /// of the column in the changed rows.
    pub lookup: Option<String>,
}

impl FollowedTable {
    /// Whether `lookup` seems to read this table.
    pub fn asks_itself(&self) -> bool {
        self.lookup.as_ref().is_some_and(|q| names(q).any(|name| name == self.table.to_lowercase()))
    }
}

/// The words of a query, in small letters. A name of a table that it reads is among them.
pub fn names(query: &str) -> impl Iterator<Item = String> + '_ {
    query
        .split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

/// What a column of a table is for: the number of the query that follows the table, that of the table for
/// it, and the position of the column. A change from before the table had the column comes without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FollowedColumn {
    pub query: usize,
    pub table: usize,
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
    /// Comes before everything is compared, which reads and writes over a connection of its own.
    fn before_compare(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Comes after each query, before its rows go into the index, and when everything was compared.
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
    /// What to look up, by the number of the table.
    keys: HashMap<usize, HashSet<String>>,
    /// It is not known which.
    all: bool,
}

impl Changed {
    fn note(&mut self, engine: &TalonEngine, dialect: Dialect, id: &str) {
        if let Ok(r) = engine.mapper().parse_ref(&Value::from(id)) {
            if is_other_text(&r, id, dialect) {
                self.all = true;
            } else {
                self.ids.insert(r.id, r.key);
            }
        }
    }

    fn is_empty(&self) -> bool {
        !self.all && self.len() == 0
    }

    fn len(&self) -> usize {
        self.ids.len() + self.keys.values().map(HashSet::len).sum::<usize>()
    }
}

pub(crate) struct Followed {
    pub(crate) engine_idx: usize,
    of: FollowedQuery,
    reader: RowReader,
    /// Of each table, whether its `lookup` reads the table itself, which cannot tell what a row belonged to
    /// before a change.
    asks_itself: Vec<bool>,
    /// By the open transaction, and by those before it.
    open: Changed,
    changed: Changed,
    /// By `look_up`.
    found: Changed,
    compare_at: Instant,
}

impl fmt::Debug for Followed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Followed").field("of", &self.of).finish_non_exhaustive()
    }
}

impl Followed {
    pub(crate) fn new(of: FollowedQuery, engine_idx: usize) -> Self {
        Self {
            engine_idx,
            reader: RowReader::for_index(of.engine.mapper(), None),
            open: Changed::default(),
            changed: Changed::default(),
            found: Changed::default(),
            asks_itself: of.tables.iter().map(FollowedTable::asks_itself).collect(),
            compare_at: Instant::now() + of.compare_in,
            of,
        }
    }

    /// The table with the name `key` (`schema.table`), if this follows it, and its number.
    pub(crate) fn table(&self, key: &str) -> Option<(usize, &FollowedTable)> {
        let is_it = |(_, t): &(usize, &FollowedTable)| {
            key.strip_prefix(t.schema.as_str()).and_then(|k| k.strip_prefix('.')) == Some(&t.table)
        };
        self.of.tables.iter().enumerate().find(is_it)
    }

    /// Notes the value of a followed column in a changed row. One that no document can have as its ID
    /// belongs to none.
    pub(crate) fn note(&mut self, table: usize, value: &str) {
        if self.of.tables[table].lookup.is_some() {
            let keys = self.open.keys.entry(table).or_default();
            if !keys.contains(value) {
                keys.insert(value.to_owned());
            }
            return;
        }
        self.open.note(&self.of.engine, self.of.dialect, value);
    }

    pub(crate) fn note_all(&mut self) {
        self.open.all = true;
    }

    /// Notes that a row of a table was there before the change.
    pub(crate) fn note_past(&mut self, table: usize) {
        self.open.all |= self.asks_itself[table];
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
        for (table, keys) in open.keys {
            self.changed.keys.entry(table).or_default().extend(keys);
        }
    }

    pub(crate) fn is_unread(&self) -> bool {
        !self.changed.is_empty()
    }

    fn wait_for_ids(&self, since: Instant) -> Option<Duration> {
        match self.changed.len() {
            0 => None,
            AT_ONCE.. => Some(Duration::ZERO),
            _ => Some(WAIT_FOR_MORE.saturating_sub(since.elapsed())),
        }
    }

    /// How long until `read`, when the first unread change came at `since`.
    pub(crate) fn wait(&self, since: Option<Instant>) -> Duration {
        let compare = self.compare_at.saturating_duration_since(Instant::now());
        since.and_then(|at| self.wait_for_ids(at)).map_or(compare, |ids| ids.min(compare))
    }

    /// Reads the changed documents, or all of them, and writes those that differ. After an error the
    /// changes are still noted. Returns whether the index was written to.
    pub(crate) fn read(&mut self, db: &mut dyn ReadRows) -> io::Result<bool> {
        let mut wrote = false;
        if self.compare_at <= Instant::now() {
            db.before_compare()?;
            let is_equal = (self.of.compare)()?;
            db.before_write()?;
            if is_equal {
                self.changed = Changed::default();
                self.compare_at = Instant::now() + self.of.compare_every;
            } else {
                self.compare_at = Instant::now() + TRY_AGAIN_IN.min(self.of.compare_every);
            }
            wrote = true;
        }
        self.look_up(db)?;
        while !self.changed.ids.is_empty() {
            let some: Vec<DocRef> = self
                .changed
                .ids
                .iter()
                .take(AT_ONCE)
                .map(|(&id, key)| DocRef { id, key: key.clone() })
                .collect();
            wrote |= self.read_some(&some, db)?;
            if some.len() == self.changed.ids.len() {
                self.changed.ids = Ids::new();
            }
            for r in &some {
                self.changed.ids.remove(&r.id);
            }
        }
        Ok(wrote)
    }

    /// Has everything compared, unless that was tried for the same reason and waits to be tried again.
    fn compare_soon(&mut self) {
        if !self.changed.all {
            self.changed.all = true;
            self.compare_at = Instant::now();
        }
    }

    /// Finds the documents of the changed rows that do not name them.
    fn look_up(&mut self, db: &mut dyn ReadRows) -> io::Result<()> {
        for (table, keys) in &self.changed.keys {
            let Some(lookup) = &self.of.tables[*table].lookup else { continue };
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            for some in keys.chunks(AT_ONCE) {
                db.rows(&lookup_for(lookup, some, self.of.dialect), &mut |_, row| {
                    if let Some(id) = row.first().and_then(|v| v.as_deref()) {
                        self.found.note(&self.of.engine, self.of.dialect, id);
                    }
                    Ok(())
                })?;
            }
        }
        self.changed.keys.clear();
        let found = std::mem::take(&mut self.found);
        if found.all {
            self.compare_soon();
        }
        self.changed.ids.extend(found.ids);
        Ok(())
    }

    fn read_some(&mut self, asked: &[DocRef], db: &mut dyn ReadRows) -> io::Result<bool> {
        let mut found: HashMap<u64, DocInput> = HashMap::with_capacity(asked.len());
        let mut layout: Option<RowLayout> = None;
        let ignore_case = self.of.dialect == Dialect::MySql;
        let sql = rows_with_ids(&self.of.query, self.reader.id_name(), asked, self.of.dialect);
        let mut twice: HashMap<u64, String> = HashMap::new();
        db.rows(&sql, &mut |columns, row| {
            let layout = match &layout {
                Some(l) => l,
                None => layout.insert(self.reader.layout("query", columns, ignore_case)?),
            };
            let cell = |i: usize| row.get(i).and_then(|v| v.as_deref()).map(Cow::Borrowed);
            let doc = self.reader.read_doc(layout, cell)?;
            require_same_text(&doc, cell(layout.id_index()).as_deref(), self.of.dialect)?;
            if let Some(other) = found.insert(doc.id, doc) {
                twice.insert(other.id, other.key);
            }
            Ok(())
        })?;
        if let Some((id, key)) = twice.iter().next() {
            let id = if key.is_empty() { &id.to_string() } else { key };
            talonsearch_core::log!(
                "talonsearch: the query returns the ID {id} more than once, so its document stays as it was; put the rows of an ID together with GROUP BY"
            );
            // Which row is right is not known. The index counts as stale until all can be compared.
            self.compare_soon();
        }
        found.retain(|id, _| !twice.contains_key(id));
        db.before_write()?;
        let engine = &self.of.engine;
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

/// Whether PostgreSQL would not find the number that an ID stands for, as with the texts `0007` and `7 `.
/// MySQL makes a number of the text.
fn is_other_text(r: &DocRef, text: &str, dialect: Dialect) -> bool {
    dialect == Dialect::Postgres && r.key.is_empty() && text != r.id.to_string()
}

/// Fails when the row of a document could not be found again by its ID, `text` in the database.
pub fn require_same_text(doc: &DocInput, text: Option<&str>, dialect: Dialect) -> io::Result<()> {
    let r = DocRef { id: doc.id, key: doc.key.clone() };
    match text.filter(|text| is_other_text(&r, text, dialect)) {
        None => Ok(()),
        Some(text) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "the ID '{text}' is a text that differs from the number {}; set `\"id_type\": \"string\"` on the index",
                r.id
            ),
        )),
    }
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

/// Where the IDs go in a `lookup`.
pub const IDS: &str = "{ids}";

/// The query for the documents that belong to the values `keys` of a followed column.
pub fn lookup_for(lookup: &str, keys: &[&str], dialect: Dialect) -> String {
    // Databases make a number of a text that they compare with one.
    let list: Vec<String> = keys.iter().map(|key| text(key, dialect)).collect();
    inner_query(lookup, dialect).replace(IDS, &list.join(", "))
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
            let column = |name: &str| Column { name: name.to_owned(), kind: ColumnKind::Text };
            let columns = ["id", "title"].map(column);
            for id in ids {
                // A `find` in these tests is for the double.
                let id = if sql.starts_with("double") { id * 2 } else { id };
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
        let mut targets = Targets::new(Vec::new(), "t").unwrap();
        let table = |table: &str, lookup: Option<&str>| FollowedTable {
            schema: "s".into(),
            table: table.into(),
            columns: vec!["post_id".into()],
            lookup: lookup.map(str::to_owned),
        };
        let compare_in = Duration::from_secs(3600);
        targets.follow_query(FollowedQuery {
            engine: Arc::clone(&engine),
            query: "SELECT id, title FROM posts".into(),
            dialect: Dialect::MySql,
            tables: vec![table("meta", None), table("halves", Some("double IN ({ids})"))],
            compare: Box::new(|| Ok(true)),
            compare_every: compare_in,
            compare_in,
        });
        let columns = ["meta_id".to_owned(), "POST_ID".to_owned()];
        assert!(targets.is_followed("s.meta") && !targets.is_followed("s.other"));
        let meta = targets.followed_columns("s.meta", &columns, true);
        let halves = targets.followed_columns("s.halves", &columns, true);
        assert_eq!(meta[0].at, Some(1));
        let note = |t: &mut Targets, column: &[FollowedColumn], id: Option<&str>| {
            t.note_row(column, false, |_| id.map(|id| Cow::Owned(id.to_owned())));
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
        note(&mut targets, &halves, Some("4"));
        targets.read_followed(&mut db).unwrap();
        assert_eq!((title(7), title(8).as_deref()), (None, Some("second")));

        // A change from before the table had the column could be of any document.
        let before = targets.followed_columns("s.meta", &columns[..1], true);
        note(&mut targets, &before, None);
        assert!(targets.is_unread());
        std::thread::sleep(WAIT_FOR_MORE);
        targets.read_followed(&mut db).unwrap();
        assert!(!targets.is_unread());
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
    fn a_damaged_document_is_written_again_or_deleted() {
        for texts in [false, true] {
            let name = format!("talon_followed_damaged_{texts}_{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            let kind = if texts { "string" } else { "integer" };
            let schema = serde_json::from_value(serde_json::json!({ "id_type": kind })).unwrap();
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

            let mut targets = Targets::new(Vec::new(), "t").unwrap();
            targets.follow_query(FollowedQuery {
                engine: Arc::clone(&engine),
                query: "SELECT id, title FROM posts".into(),
                dialect: Dialect::MySql,
                tables: vec![FollowedTable {
                    schema: "s".into(),
                    table: "posts".into(),
                    columns: vec!["id".into()],
                    lookup: None,
                }],
                compare: Box::new(|| Ok(true)),
                compare_every: Duration::from_secs(3600),
                compare_in: Duration::from_secs(3600),
            });
            let column = targets.followed_columns("s.posts", &["id".to_owned()], true);
            // The database no longer has 2, and never had 9.
            for n in ["1", "2", "9"] {
                targets.note_row(&column, false, |_| Some(Cow::Borrowed(n)));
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
        let find = "SELECT a FROM t WHERE b IN ({ids}) OR c IN ({ids}) ; ";
        assert_eq!(
            lookup_for(find, &["1", "x'y"], Dialect::Postgres),
            "SELECT a FROM t WHERE b IN ('1', 'x''y') OR c IN ('1', 'x''y')"
        );
    }
}
