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
/// `wal_dirty` for each engine after a write to it.
fn apply_in_order(
    engines: &[Arc<TalonEngine>],
    wal_dirty: &mut [bool],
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
        }
        if !upserts.is_empty() {
            engines[idx].upsert_batch_live(std::mem::take(upserts))?;
            wal_dirty[idx] = true;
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
    followed: Vec<Followed>,
    /// When the first change came whose documents are not read yet.
    unread_since: Option<Instant>,
}

impl Targets {
    /// `true_text` is how the database prints a true boolean.
    pub fn new(entries: TableEngines, true_text: &str) -> io::Result<Self> {
        let mut engines: Vec<Arc<TalonEngine>> = Vec::new();
        let mut tables = HashMap::new();
        let mut mappings = Vec::with_capacity(entries.len());
        for (m, engine) in entries {
            let reader = Arc::new(RowReader::for_table(&m, &engine, true_text)?);
            let at = engines.iter().position(|e| Arc::ptr_eq(e, &engine)).unwrap_or_else(|| {
                engines.push(engine);
                engines.len() - 1
            });
            tables.insert(format!("{}.{}", m.schema, m.table), (reader, at));
            mappings.push(m);
        }
        let wal_dirty = vec![false; engines.len()];
        Ok(Self {
            engines,
            tables,
            mappings,
            pending: Vec::new(),
            in_tx: false,
            wal_dirty,
            followed: Vec::new(),
            unread_since: None,
        })
    }

    /// Follows the tables of a query. They count as mapped ones, but their rows go to no index.
    pub fn follow_query(&mut self, query: FollowedQuery) {
        for FollowedTable { schema, table, .. } in &query.tables {
            if !self.mappings.iter().any(|m| m.schema == *schema && m.table == *table) {
                self.mappings.push(TableMapping {
                    schema: schema.clone(),
                    table: table.clone(),
                    ..TableMapping::default()
                });
            }
        }
        self.engines.push(Arc::clone(&query.engine));
        self.wal_dirty.push(false);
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
            let Some((table, followed)) = f.table(key) else { continue };
            for name in &followed.columns {
                let is_it = |c: &String| c == name || (ignore_case && c.eq_ignore_ascii_case(name));
                out.push(FollowedColumn { query, table, at: columns.iter().position(is_it) });
            }
        }
        out
    }

    /// Whether changes of `schema.table` matter to an index.
    pub fn is_followed(&self, key: &str) -> bool {
        self.tables.contains_key(key) || self.followed.iter().any(|f| f.table(key).is_some())
    }

    /// Notes a changed row. `cell` has the value at a position, or `None` for NULL. `has_past` when the row
    /// was there before, and may have belonged to another document.
    pub fn note_row<'a>(
        &mut self,
        columns: &[FollowedColumn],
        has_past: bool,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) {
        for column in columns {
            let query = &mut self.followed[column.query];
            if has_past {
                query.note_past(column.table);
            }
            match column.at.map(&cell) {
                Some(Some(value)) => query.note(column.table, &value),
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
        let of_key = self.followed.iter_mut().filter(|f| f.table(key).is_some());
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
        if self.is_unread() {
            db.wait_until_visible()?;
        }
        for f in &mut self.followed {
            // An error can come after a write.
            let was_dirty = std::mem::replace(&mut self.wal_dirty[f.engine_idx], true);
            self.wal_dirty[f.engine_idx] = f.read(db)? || was_dirty;
        }
        self.unread_since = self.is_unread().then(Instant::now);
        Ok(())
    }

    /// How to read the rows of a mapped `schema.table`, and the position of its engine.
    pub fn table(&self, key: &str) -> Option<(&Arc<RowReader>, usize)> {
        self.tables.get(key).map(|(reader, at)| (reader, *at))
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
        apply_in_order(&self.engines, &mut self.wal_dirty, self.pending.drain(..))
    }

    /// Keeps a write for the end of the transaction and returns its position, or makes it at once
    /// when there is none.
    pub fn write(&mut self, engine_idx: usize, op: DocOp) -> io::Result<Option<usize>> {
        let op = PendingOp { engine_idx, op };
        if self.in_tx {
            self.pending.push(op);
            return Ok(Some(self.pending.len() - 1));
        }
        apply_in_order(&self.engines, &mut self.wal_dirty, [op])?;
        Ok(None)
    }

    /// The write at a position that `write` returned in this transaction.
    pub fn pending(&self, at: usize) -> &DocOp {
        &self.pending[at].op
    }

    /// Empties an index, unless it holds other tables too. Returns whether it did.
    pub fn clear(&mut self, engine_idx: usize) -> io::Result<bool> {
        if self.tables.values().filter(|(_, at)| *at == engine_idx).count() > 1 {
            return Ok(false);
        }
        self.write_pending()?;
        self.engines[engine_idx].clear()?;
        self.wal_dirty[engine_idx] = true;
        Ok(true)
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

    pub fn compact_all(&self, threads: usize) -> io::Result<()> {
        for engine in &self.engines {
            if engine.segment_count() > 1 {
                engine.compact(threads)?;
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
        apply_in_order(
            &engines,
            &mut dirty,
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
    fn an_index_of_two_tables_is_not_emptied_and_keeps_open_writes() {
        let root = std::env::temp_dir().join(format!("talon_cdc_targets_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let [shared, own] = ["shared", "own"].map(|n| {
            Arc::new(TalonEngine::create_empty(&root.join(n), IndexSchema::default()).unwrap())
        });
        let table = |name: &str| TableMapping {
            schema: "app".into(),
            table: name.into(),
            ..TableMapping::default()
        };
        let entries = vec![
            (table("a"), Arc::clone(&shared)),
            (table("b"), Arc::clone(&shared)),
            (table("c"), Arc::clone(&own)),
        ];
        let mut targets = Targets::new(entries, "t").unwrap();
        let at = |t: &Targets, key| t.table(key).unwrap().1;
        assert_eq!(["app.a", "app.b", "app.c"].map(|k| at(&targets, k)), [0, 0, 1]);
        let doc = |id| DocOp::Upsert(DocInput { id, ..DocInput::default() });

        assert_eq!(targets.write(1, doc(1)).unwrap(), None);
        targets.begin();
        assert_eq!(targets.write(0, doc(2)).unwrap(), Some(0));
        assert!(!targets.clear(0).unwrap());
        assert!(matches!(targets.pending(0), DocOp::Upsert(d) if d.id == 2));
        assert!(shared.get_doc(2).unwrap().is_none());
        // Emptying an index of one table comes after the writes before it.
        assert!(targets.clear(1).unwrap());
        assert!(shared.get_doc(2).unwrap().is_some() && own.get_doc(1).unwrap().is_none());
        targets.write(0, doc(3)).unwrap();
        targets.roll_back();
        targets.begin();
        targets.write(0, doc(4)).unwrap();
        targets.commit().unwrap();
        assert!(targets.is_idle());
        assert!(shared.get_doc(3).unwrap().is_none() && shared.get_doc(4).unwrap().is_some());
        drop((targets, shared, own));
        let _ = std::fs::remove_dir_all(&root);
    }
}
