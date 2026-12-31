//! The indexes that tables go to, and the writes of a transaction to them.

use crate::followed::{Followed, FollowedColumn, FollowedQuery, FollowedTable, ReadRows};
use crate::{RowReader, TableEngines, TableMapping};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use talonsearch_core::doc::DocInput;
use talonsearch_core::mapping::DocRef;
use talonsearch_core::TalonEngine;

#[derive(Debug)]
pub enum DocOp {
    Upsert(DocInput),
    Delete(DocRef),
}

/// One write, and the position of the engine it goes to.
#[derive(Debug)]
pub struct PendingOp {
    pub engine_idx: usize,
    pub op: DocOp,
}

/// Applies `ops` in order. Neighbours of one kind for one engine go in as one batch. Sets
/// `wal_dirty` and `synced` for each engine after a write to it.
fn apply_in_order(
    engines: &[Arc<TalonEngine>],
    wal_dirty: &mut [bool],
    synced: &mut [bool],
    ops: impl IntoIterator<Item = PendingOp>,
) -> io::Result<()> {
    let mut batch_engine = 0;
    // At most one of these holds anything.
    let mut upserts: Vec<DocInput> = Vec::new();
    let mut deletes: Vec<DocRef> = Vec::new();
    let mut write = |idx: usize, upserts: &mut Vec<DocInput>, deletes: &mut Vec<DocRef>| {
        if !deletes.is_empty() {
            engines[idx].delete_refs(deletes)?;
            deletes.clear();
            wal_dirty[idx] = true;
            synced[idx] = true;
        }
        if !upserts.is_empty() {
            engines[idx].upsert_batch_live(std::mem::take(upserts))?;
            wal_dirty[idx] = true;
            synced[idx] = true;
        }
        io::Result::Ok(())
    };
    for PendingOp { engine_idx, op } in ops {
        let other_kind = match op {
            DocOp::Upsert(_) => !deletes.is_empty(),
            DocOp::Delete(_) => !upserts.is_empty(),
        };
        if other_kind || engine_idx != batch_engine {
            write(batch_engine, &mut upserts, &mut deletes)?;
            batch_engine = engine_idx;
        }
        match op {
            DocOp::Upsert(doc) => upserts.push(doc),
            DocOp::Delete(id) => deletes.push(id),
        }
    }
    write(batch_engine, &mut upserts, &mut deletes)
}

/// After how many commits the files of an index are merged, when there is something to merge.
pub const COMPACT_EVERY: u64 = 1_000;

/// How long a position may wait to be saved while more commits arrive. Each save waits for the disk.
pub const SAVE_EVERY: Duration = Duration::from_millis(100);

/// The indexes that mapped tables go to, and the open transaction.
#[derive(Debug)]
pub struct Targets {
    engines: Vec<Arc<TalonEngine>>,
    /// Of `schema.table`: how to read its rows, and the position of its engine.
    tables: HashMap<String, (Arc<RowReader>, usize)>,
    mappings: Vec<TableMapping>,
    pending: Vec<PendingOp>,
    in_tx: bool,
    /// The engines with writes that may not be on disk yet.
    wal_dirty: Vec<bool>,
    /// The engines that received an applied write or completed followed-query sync since `take_synced`.
    synced: Vec<bool>,
    followed: Vec<Followed>,
    /// When the first change came whose documents are not read yet.
    unread_since: Option<Instant>,
    /// Whether `schema.table` lookups match ASCII-case-insensitively
    /// (MySQL/MariaDB `lower_case_table_names != 0`).
    case_insensitive_tables: bool,
}

impl Targets {
    pub fn new(entries: TableEngines) -> Self {
        let mut engines: Vec<Arc<TalonEngine>> = Vec::with_capacity(entries.len());
        let mut tables = HashMap::new();
        let mut mappings = Vec::with_capacity(entries.len());
        for (m, engine) in entries {
            let reader = Arc::new(RowReader::for_index_with_where(
                engine.mapper(),
                m.soft_delete_col.clone(),
                m.row_predicate.clone(),
            ));
            tables.insert(format!("{}.{}", m.schema, m.table), (reader, engines.len()));
            engines.push(engine);
            mappings.push(m);
        }
        let wal_dirty = vec![false; engines.len()];
        let synced = vec![false; engines.len()];
        Self {
            engines,
            tables,
            mappings,
            pending: Vec::new(),
            in_tx: false,
            wal_dirty,
            synced,
            followed: Vec::new(),
            unread_since: None,
            case_insensitive_tables: false,
        }
    }

    /// Enables or disables ASCII-case-insensitive `schema.table` lookups across direct mappings
    /// and followed-query dependencies.
    pub const fn set_case_insensitive_tables(&mut self, insensitive: bool) {
        self.case_insensitive_tables = insensitive;
    }

    /// Follows the tables of a query. They count as mapped ones, but their rows go to no index.
    pub fn follow_query(&mut self, query: FollowedQuery) {
        for FollowedTable { schema, table, .. } in &query.tables {
            let exists = self.mappings.iter().any(|m| {
                if self.case_insensitive_tables {
                    m.schema.eq_ignore_ascii_case(schema) && m.table.eq_ignore_ascii_case(table)
                } else {
                    m.schema == *schema && m.table == *table
                }
            });
            if !exists {
                self.mappings.push(TableMapping {
                    schema: schema.clone(),
                    table: table.clone(),
                    ..TableMapping::default()
                });
            }
        }
        self.engines.push(Arc::clone(&query.engine));
        self.wal_dirty.push(false);
        self.synced.push(false);
        self.followed.push(Followed::new(query, self.engines.len() - 1));
    }

    /// The columns of `schema.table` that queries follow, in a change where the table has `columns`.
    pub fn followed_columns(
        &self,
        key: &str,
        columns: &[String],
        ignore_case: bool,
    ) -> Vec<FollowedColumn> {
        let mut out = Vec::new();
        for (query, f) in self.followed.iter().enumerate() {
            let Some(FollowedTable { column, .. }) =
                f.table_matching(key, self.case_insensitive_tables)
            else {
                continue;
            };
            let is_it = |c: &String| c == column || (ignore_case && c.eq_ignore_ascii_case(column));
            out.push(FollowedColumn { query, at: columns.iter().position(is_it) });
        }
        out
    }

    /// Whether changes of `schema.table` matter to an index.
    pub fn is_followed(&self, key: &str) -> bool {
        self.table(key).is_some()
            || self
                .followed
                .iter()
                .any(|f| f.table_matching(key, self.case_insensitive_tables).is_some())
    }

    /// Notes a changed row. `cell` has the value at a position, or `None` for NULL.
    pub fn note_row<'a>(
        &mut self,
        columns: &[FollowedColumn],
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) {
        for column in columns {
            let query = &mut self.followed[column.query];
            match column.at.map(&cell) {
                Some(Some(value)) => query.note(&value),
                Some(None) => {}
                None => query.note_all(),
            }
        }
        self.note_done();
    }

    /// Notes that any document of a query may have changed.
    pub fn note_all(&mut self, query: usize) {
        self.followed[query].note_all();
        self.note_done();
    }

    /// The same for each query that follows `schema.table`. Returns whether there is one.
    pub fn note_all_of(&mut self, key: &str) -> bool {
        let ignore_case = self.case_insensitive_tables;
        let of_key =
            self.followed.iter_mut().filter(|f| f.table_matching(key, ignore_case).is_some());
        let found = of_key.map(Followed::note_all).count() > 0;
        self.note_done();
        found
    }

    fn note_done(&mut self) {
        if !self.in_tx {
            self.commit_notes();
        }
    }

    fn commit_notes(&mut self) {
        for f in &mut self.followed {
            f.commit();
        }
        if self.is_unread() {
            self.unread_since.get_or_insert_with(Instant::now);
        }
    }

    /// Whether a query follows a table that changed, and has not read the documents yet. Until then no
    /// position after the change may be saved.
    pub fn is_unread(&self) -> bool {
        self.followed.iter().any(Followed::is_unread)
    }

    /// How long to wait for more changes before `read_followed`. `None` while a transaction is open, or
    /// when no query is followed.
    pub fn read_in(&self) -> Option<Duration> {
        if !self.is_idle() {
            return None;
        }
        self.followed.iter().map(|f| f.wait(self.unread_since)).min()
    }

    /// Reads the documents that have changed and writes them. After an error, all are still noted.
    pub fn read_followed(&mut self, db: &mut dyn ReadRows) -> io::Result<()> {
        if self.followed.iter().any(Followed::has_changed) {
            db.wait_until_visible()?;
        }
        for f in &mut self.followed {
            // An error can come after a write.
            let was_dirty = std::mem::replace(&mut self.wal_dirty[f.engine_idx], true);
            let outcome = f.read(db)?;
            self.wal_dirty[f.engine_idx] = outcome.wrote || was_dirty;
            if outcome.synced {
                self.synced[f.engine_idx] = true;
            }
        }
        self.unread_since = self.is_unread().then(Instant::now);
        Ok(())
    }

    /// Returns and clears the per-engine flags for indexes that received an applied write or
    /// completed followed-query sync since the previous call.
    pub fn take_synced(&mut self) -> Vec<bool> {
        let mut out = vec![false; self.engines.len()];
        std::mem::swap(&mut self.synced, &mut out);
        out
    }

    /// Returns the registered direct-mapping key (`schema.table`) matching `key`, comparing
    /// ASCII-case-insensitively when `case_insensitive_tables` is enabled.
    pub fn table_key(&self, key: &str) -> Option<&str> {
        if let Some((k, _)) = self.tables.get_key_value(key) {
            return Some(k.as_str());
        }
        if !self.case_insensitive_tables {
            return None;
        }
        self.tables.keys().find(|k| k.eq_ignore_ascii_case(key)).map(String::as_str)
    }

    /// How to read the rows of a mapped `schema.table`, and the position of its engine.
    pub fn table(&self, key: &str) -> Option<(&Arc<RowReader>, usize)> {
        if let Some((reader, at)) = self.tables.get(key) {
            return Some((reader, *at));
        }
        if !self.case_insensitive_tables {
            return None;
        }
        self.tables
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, (reader, at))| (reader, *at))
    }

    pub fn mappings(&self) -> &[TableMapping] {
        &self.mappings
    }

    pub fn engines(&self) -> &[Arc<TalonEngine>] {
        &self.engines
    }

    pub const fn is_idle(&self) -> bool {
        !self.in_tx && self.pending.is_empty()
    }

    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty() || self.followed.iter().any(Followed::has_open)
    }

    /// Starts a transaction and forgets one that was not finished.
    pub fn begin(&mut self) {
        self.in_tx = true;
        self.forget_open();
    }

    pub fn roll_back(&mut self) {
        self.in_tx = false;
        self.forget_open();
    }

    fn forget_open(&mut self) {
        self.pending.clear();
        for f in &mut self.followed {
            f.forget_open();
        }
    }

    pub fn commit(&mut self) -> io::Result<()> {
        self.write_pending()?;
        self.in_tx = false;
        self.commit_notes();
        Ok(())
    }

    fn write_pending(&mut self) -> io::Result<()> {
        apply_in_order(&self.engines, &mut self.wal_dirty, &mut self.synced, self.pending.drain(..))
    }

    /// Keeps a write for the end of the transaction and returns its position, or makes it at once
    /// when there is none.
    pub fn write(&mut self, engine_idx: usize, op: DocOp) -> io::Result<Option<usize>> {
        let op = PendingOp { engine_idx, op };
        if self.in_tx {
            self.pending.push(op);
            return Ok(Some(self.pending.len() - 1));
        }
        apply_in_order(&self.engines, &mut self.wal_dirty, &mut self.synced, [op])?;
        Ok(None)
    }

    /// The write at a position that `write` returned in this transaction.
    pub fn pending(&self, at: usize) -> &DocOp {
        &self.pending[at].op
    }

    /// Empties an index, after the writes before that.
    pub fn clear(&mut self, engine_idx: usize) -> io::Result<()> {
        self.write_pending()?;
        self.engines[engine_idx].clear()?;
        self.wal_dirty[engine_idx] = true;
        self.synced[engine_idx] = true;
        Ok(())
    }

    /// Whether there are writes that may not be on disk yet.
    pub fn is_dirty(&self) -> bool {
        self.wal_dirty.contains(&true)
    }

    /// Puts every write on disk. A position is saved only after that.
    pub fn sync(&mut self) -> io::Result<()> {
        for (engine, dirty) in self.engines.iter().zip(&mut self.wal_dirty) {
            if *dirty {
                engine.sync_wal()?;
                *dirty = false;
            }
        }
        Ok(())
    }

    pub fn compact_all_tiered(&self, threads: usize) -> io::Result<()> {
        for engine in &self.engines {
            engine.compact_tiered(threads)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use talonsearch_core::schema::IndexSchema;

    #[test]
    fn writes_keep_their_order_across_kinds_and_engines() {
        let root = std::env::temp_dir().join(format!("talon_cdc_ops_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let engines: Vec<Arc<TalonEngine>> = ["a", "b", "c"]
            .map(|n| TalonEngine::create_empty(&root.join(n), IndexSchema::default()).unwrap())
            .map(Arc::new)
            .into();
        let put = |engine_idx, id, title: &str| PendingOp {
            engine_idx,
            op: DocOp::Upsert(DocInput { id, title: title.to_owned(), ..DocInput::default() }),
        };
        let del = |engine_idx, id: u64| PendingOp { engine_idx, op: DocOp::Delete(id.into()) };
        let mut dirty = vec![false; 3];
        let mut synced = vec![false; 3];
        apply_in_order(
            &engines,
            &mut dirty,
            &mut synced,
            [
                put(0, 1, "first"),
                put(0, 2, "kept"),
                del(0, 1),
                put(1, 1, "gone"),
                put(0, 1, "last"),
                del(1, 1),
                del(0, 3),
                put(0, 3, "back"),
            ],
        )
        .unwrap();
        let title = |e: usize, id| engines[e].get_doc(id).unwrap().map(|d| d.title.clone());
        assert_eq!(title(0, 1).as_deref(), Some("last"));
        assert_eq!(title(0, 2).as_deref(), Some("kept"));
        assert_eq!(title(0, 3).as_deref(), Some("back"));
        assert_eq!(title(1, 1), None);
        assert_eq!(dirty, [true, true, false]);
        drop(engines);
        let _ = std::fs::remove_dir_all(&root);
    }
    #[test]
    fn an_index_is_emptied_after_the_writes_before_that() {
        let root = std::env::temp_dir().join(format!("talon_cdc_targets_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let [a, b] = ["a", "b"].map(|n| {
            Arc::new(TalonEngine::create_empty(&root.join(n), IndexSchema::default()).unwrap())
        });
        let table = |name: &str| TableMapping {
            schema: "app".into(),
            table: name.into(),
            ..TableMapping::default()
        };
        let mut targets =
            Targets::new(vec![(table("a"), Arc::clone(&a)), (table("b"), Arc::clone(&b))]);
        assert_eq!(["app.a", "app.b"].map(|k| targets.table(k).unwrap().1), [0, 1]);
        let doc = |id| DocOp::Upsert(DocInput { id, ..DocInput::default() });

        assert_eq!(targets.write(1, doc(1)).unwrap(), None);
        targets.begin();
        assert_eq!(targets.write(0, doc(2)).unwrap(), Some(0));
        assert!(matches!(targets.pending(0), DocOp::Upsert(d) if d.id == 2));
        assert!(a.get_doc(2).unwrap().is_none());
        targets.clear(1).unwrap();
        assert!(a.get_doc(2).unwrap().is_some() && b.get_doc(1).unwrap().is_none());
        targets.write(0, doc(3)).unwrap();
        targets.roll_back();
        targets.begin();
        targets.write(0, doc(4)).unwrap();
        targets.commit().unwrap();
        assert!(targets.is_idle());
        assert!(a.get_doc(3).unwrap().is_none() && a.get_doc(4).unwrap().is_some());
        drop((targets, a, b));
        let _ = std::fs::remove_dir_all(&root);
    }
}
