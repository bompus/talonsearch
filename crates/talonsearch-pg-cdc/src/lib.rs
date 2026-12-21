pub mod pgoutput;
pub mod wire;

use crate::pgoutput::{decode_pgoutput, format_lsn, parse_lsn, PgOutputMsg, TupleValue};
use rustc_hash::FxHashMap;
use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use talonsearch_cdc_common::write_atomic_file;
pub use talonsearch_cdc_common::TableMapping;
use talonsearch_cdc_common::{Column, ColumnKind, RowLayout, RowReader};
use talonsearch_core::doc::DocInput;
use talonsearch_core::mapping::DocRef;
use talonsearch_core::TalonEngine;

/// Reads one row's current document from the database, or `None` when the row is gone.
pub type FetchRow =
    Arc<dyn Fn(&TableMapping, &RowReader, &str) -> io::Result<Option<DocInput>> + Send + Sync>;

/// A mapped relation: where its rows go and how to read them.
#[derive(Debug, Clone)]
struct ResolvedRelation {
    /// Position in `mapping_list`.
    mapping: usize,
    engine_idx: usize,
    reader: Arc<RowReader>,
    layout: RowLayout,
}

/// JSON kind of a PostgreSQL type OID.
pub const fn pg_kind(oid: u32) -> ColumnKind {
    match oid {
        16 => ColumnKind::Bool,
        20 | 21 | 23 | 26 | 700 | 701 | 1700 => ColumnKind::Number,
        114 | 3802 => ColumnKind::Json,
        _ => ColumnKind::Text,
    }
}

fn cell(tuple: &[TupleValue], i: usize) -> Option<Cow<'_, str>> {
    match tuple.get(i) {
        Some(TupleValue::Text(s)) => Some(Cow::Borrowed(s)),
        _ => None,
    }
}

#[derive(Debug, Default)]
pub struct CdcStats {
    pub inserts: u64,
    pub updates: u64,
    pub deletes: u64,
    pub commits: u64,
    pub backfilled: u64,
    pub truncates: u64,
    pub last_lsn: u64,
}

enum DocOp {
    Upsert(DocInput),
    Delete(DocRef),
}

struct PendingOp {
    engine_idx: usize,
    op: DocOp,
}

/// Stateful `pgoutput` logical-replication consumer that maps committed WAL rows into one or more
/// `TalonEngine` instances (one per table when `index_dir` is set), batches writes per transaction,
/// handles soft-deletes, preserves unchanged TOAST columns, and atomically persists LSNs.
pub struct CdcProcessor {
    engines: Vec<Arc<TalonEngine>>,
    mappings: FxHashMap<String, (Arc<RowReader>, usize)>,
    mapping_list: Vec<TableMapping>,
    relations: FxHashMap<u32, ResolvedRelation>,
    checkpoint_path: Option<PathBuf>,
    in_tx: bool,
    pending: Vec<PendingOp>,
    /// Maps `(engine_idx, doc_id) -> last index in `pending`` for O(1) TOAST lookups inside large transactions.
    pending_idx: FxHashMap<(usize, u64), usize>,
    wal_dirty: Vec<bool>,
    fetch_row: Option<FetchRow>,
    pub stats: CdcStats,
}

impl std::fmt::Debug for CdcProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CdcProcessor")
            .field("engines", &self.engines.len())
            .field("in_tx", &self.in_tx)
            .field("pending", &self.pending.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl CdcProcessor {
    /// Creates a processor routing all `mappings` to a single shared `TalonEngine`.
    pub fn new(
        engine: Arc<TalonEngine>,
        mappings: Vec<TableMapping>,
        checkpoint_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let pairs: Vec<(TableMapping, Arc<TalonEngine>)> =
            mappings.into_iter().map(|m| (m, Arc::clone(&engine))).collect();
        Self::new_multi_with_default(Some(engine), pairs, checkpoint_path)
    }

    /// Creates a multi-table processor where each `TableMapping` routes to its own `TalonEngine`
    /// (sharing engines automatically when two entries point to the same `Arc<TalonEngine>`).
    pub fn new_multi(
        entries: Vec<(TableMapping, Arc<TalonEngine>)>,
        checkpoint_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        Self::new_multi_with_default(None, entries, checkpoint_path)
    }

    fn new_multi_with_default(
        default_engine: Option<Arc<TalonEngine>>,
        entries: Vec<(TableMapping, Arc<TalonEngine>)>,
        checkpoint_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let mut engines: Vec<Arc<TalonEngine>> = Vec::new();
        if let Some(def) = default_engine {
            engines.push(def);
        }
        let mut map = FxHashMap::default();
        let mut mapping_list = Vec::with_capacity(entries.len());
        for (m, eng) in entries {
            let engine_idx = if let Some(idx) = engines.iter().position(|e| Arc::ptr_eq(e, &eng)) {
                idx
            } else {
                let idx = engines.len();
                engines.push(eng);
                idx
            };
            let reader = Arc::new(RowReader::for_table(&m, &engines[engine_idx], "t")?);
            map.insert(format!("{}.{}", m.schema, m.table), (reader, engine_idx));
            mapping_list.push(m);
        }
        let last_lsn = if let Some(ref p) = checkpoint_path {
            if p.exists() {
                let raw = fs::read_to_string(p)?;
                parse_lsn(&raw).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("corrupt checkpoint LSN in {}: {e}", p.display()),
                    )
                })?
            } else {
                0
            }
        } else {
            0
        };
        let wal_dirty = vec![false; engines.len()];
        Ok(Self {
            engines,
            mappings: map,
            mapping_list,
            relations: FxHashMap::default(),
            checkpoint_path,
            in_tx: false,
            pending: Vec::new(),
            pending_idx: FxHashMap::default(),
            wal_dirty,
            fetch_row: None,
            stats: CdcStats { last_lsn, ..CdcStats::default() },
        })
    }

    /// Sets how to read a row when a change leaves out a large value this index does not hold.
    pub fn set_fetch_row(&mut self, f: FetchRow) {
        self.fetch_row = Some(f);
    }

    pub const fn last_lsn(&self) -> u64 {
        self.stats.last_lsn
    }

    pub const fn is_idle(&self) -> bool {
        !self.in_tx && self.pending.is_empty()
    }

    /// Returns the primary engine (the first configured engine).
    pub fn engine(&self) -> &Arc<TalonEngine> {
        &self.engines[0]
    }

    /// Returns the target engine for a mapped `schema.table`.
    pub fn engine_for_table(&self, schema: &str, table: &str) -> Option<&Arc<TalonEngine>> {
        let key = format!("{schema}.{table}");
        self.mappings.get(&key).map(|(_, idx)| &self.engines[*idx])
    }

    pub(crate) fn reader_for_table(&self, schema: &str, table: &str) -> Option<Arc<RowReader>> {
        self.mappings.get(&format!("{schema}.{table}")).map(|(r, _)| Arc::clone(r))
    }

    pub fn engines(&self) -> &[Arc<TalonEngine>] {
        &self.engines
    }

    pub fn mappings(&self) -> &[TableMapping] {
        &self.mapping_list
    }

    pub fn compact_all(&self, threads: usize) -> io::Result<()> {
        for eng in &self.engines {
            if eng.segment_count() > 1 {
                eng.compact(threads)?;
            }
        }
        Ok(())
    }

    pub fn compact_all_tiered(&self, threads: usize) -> io::Result<()> {
        for eng in &self.engines {
            let _ = eng.compact_tiered(threads)?;
        }
        Ok(())
    }

    pub fn record_checkpoint(&mut self, lsn: u64) -> io::Result<()> {
        if lsn > self.stats.last_lsn {
            // Fsync WAL on EVERY engine with uncommitted mapped writes before advancing checkpoint.
            for (idx, dirty) in self.wal_dirty.iter_mut().enumerate() {
                if *dirty {
                    self.engines[idx].sync_wal()?;
                    *dirty = false;
                }
            }
            self.stats.last_lsn = lsn;
            if let Some(ref p) = self.checkpoint_path {
                write_lsn_atomic(p, lsn)?;
            }
        }
        Ok(())
    }

    /// Process one raw `pgoutput` binary message payload.
    pub fn apply_raw_message(&mut self, payload: &[u8]) -> io::Result<()> {
        let msg = decode_pgoutput(payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.apply_message(msg)
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        self.pending_idx.clear();
        let mut cur_eng: Option<usize> = None;
        let mut upserts: Vec<DocInput> = Vec::new();
        let mut deletes: Vec<DocRef> = Vec::new();
        let flush_run = |eng_idx: usize,
                         engines: &[Arc<TalonEngine>],
                         wal_dirty: &mut [bool],
                         upserts: &mut Vec<DocInput>,
                         deletes: &mut Vec<DocRef>|
         -> io::Result<()> {
            if !deletes.is_empty() {
                engines[eng_idx].delete_refs(deletes)?;
                deletes.clear();
                wal_dirty[eng_idx] = true;
            }
            if !upserts.is_empty() {
                engines[eng_idx].upsert_batch_live(std::mem::take(upserts))?;
                wal_dirty[eng_idx] = true;
            }
            Ok(())
        };
        for PendingOp { engine_idx, op } in self.pending.drain(..) {
            if cur_eng.is_some_and(|prev| prev != engine_idx) {
                flush_run(
                    cur_eng.unwrap(),
                    &self.engines,
                    &mut self.wal_dirty,
                    &mut upserts,
                    &mut deletes,
                )?;
            }
            cur_eng = Some(engine_idx);
            match op {
                DocOp::Upsert(doc) => {
                    if !deletes.is_empty() {
                        self.engines[engine_idx].delete_refs(&deletes)?;
                        deletes.clear();
                        self.wal_dirty[engine_idx] = true;
                    }
                    upserts.push(doc);
                }
                DocOp::Delete(id) => {
                    if !upserts.is_empty() {
                        self.engines[engine_idx].upsert_batch_live(std::mem::take(&mut upserts))?;
                        self.wal_dirty[engine_idx] = true;
                    }
                    deletes.push(id);
                }
            }
        }
        if let Some(eng_idx) = cur_eng {
            flush_run(eng_idx, &self.engines, &mut self.wal_dirty, &mut upserts, &mut deletes)?;
        }
        Ok(())
    }

    fn apply_or_queue(&mut self, engine_idx: usize, op: DocOp) -> io::Result<()> {
        if self.in_tx {
            let doc_id = match &op {
                DocOp::Upsert(doc) => doc.id,
                DocOp::Delete(r) => r.id,
            };
            let idx = self.pending.len();
            self.pending.push(PendingOp { engine_idx, op });
            self.pending_idx.insert((engine_idx, doc_id), idx);
            return Ok(());
        }
        match op {
            DocOp::Upsert(doc) => self.engines[engine_idx].upsert_live(doc)?,
            DocOp::Delete(id) => {
                self.engines[engine_idx].delete_refs(&[id])?;
            }
        }
        self.wal_dirty[engine_idx] = true;
        Ok(())
    }

    pub fn apply_message(&mut self, msg: PgOutputMsg) -> io::Result<()> {
        match msg {
            PgOutputMsg::Begin { .. } => {
                self.in_tx = true;
                self.pending.clear();
                self.pending_idx.clear();
            }
            PgOutputMsg::Relation { rel_id, namespace, name, columns, .. } => {
                let key = format!("{namespace}.{name}");
                if let Some((reader, engine_idx)) = self.mappings.get(&key) {
                    let have: Vec<Column> = columns
                        .iter()
                        .map(|c| Column { name: c.name.clone(), kind: pg_kind(c.type_oid) })
                        .collect();
                    let layout = reader.layout(&format!("relation {key}"), &have, false)?;
                    self.relations.insert(
                        rel_id,
                        ResolvedRelation {
                            mapping: self
                                .mapping_list
                                .iter()
                                .position(|m| m.schema == namespace && m.table == name)
                                .unwrap_or(0),
                            engine_idx: *engine_idx,
                            reader: Arc::clone(reader),
                            layout,
                        },
                    );
                }
            }
            PgOutputMsg::Insert { rel_id, tuple } => {
                if let Some((engine_idx, id, is_deleted)) =
                    self.check_soft_delete(rel_id, &tuple, None)?
                {
                    if is_deleted {
                        let _ = (engine_idx, id);
                    } else if let Some(doc) = self.tuple_to_doc(rel_id, &tuple, None, None)? {
                        self.apply_or_queue(engine_idx, DocOp::Upsert(doc))?;
                        self.stats.inserts += 1;
                    }
                }
            }
            PgOutputMsg::Update { rel_id, old_tuple, new_tuple } => {
                let mut changed_old_id = None;
                if let Some(ref old) = old_tuple {
                    if let (Some((_, old_id)), Some((_, new_id))) = (
                        self.extract_engine_and_id(rel_id, old)?,
                        self.extract_engine_and_id(rel_id, &new_tuple)?,
                    ) {
                        if old_id != new_id {
                            changed_old_id = Some(old_id);
                        }
                    }
                }
                if let Some((engine_idx, new_id, is_deleted)) =
                    self.check_soft_delete(rel_id, &new_tuple, old_tuple.as_deref())?
                {
                    if is_deleted {
                        if let Some(old_id) = changed_old_id {
                            self.apply_or_queue(engine_idx, DocOp::Delete(old_id))?;
                        }
                        self.apply_or_queue(engine_idx, DocOp::Delete(new_id))?;
                        self.stats.deletes += 1;
                    } else {
                        // Build the replacement doc BEFORE deleting `old_id` so unchanged TOAST
                        // columns resolve cleanly against the previous row even across PK updates.
                        let new_doc = self.tuple_to_doc(
                            rel_id,
                            &new_tuple,
                            old_tuple.as_deref(),
                            changed_old_id.as_ref(),
                        )?;
                        if let Some(old_id) = changed_old_id {
                            self.apply_or_queue(engine_idx, DocOp::Delete(old_id))?;
                        }
                        if let Some(doc) = new_doc {
                            self.apply_or_queue(engine_idx, DocOp::Upsert(doc))?;
                            self.stats.updates += 1;
                        }
                    }
                }
            }
            PgOutputMsg::Delete { rel_id, key_tuple } => {
                if let Some((engine_idx, id)) = self.extract_engine_and_id(rel_id, &key_tuple)? {
                    self.apply_or_queue(engine_idx, DocOp::Delete(id))?;
                    self.stats.deletes += 1;
                }
            }
            PgOutputMsg::Commit { end_lsn, .. } => {
                self.flush_pending()?;
                self.in_tx = false;
                self.stats.commits += 1;
                self.record_checkpoint(end_lsn)?;
            }
            PgOutputMsg::Truncate { rel_ids } => {
                self.stats.truncates += 1;
                for rel_id in rel_ids {
                    let Some(engine_idx) = self.relations.get(&rel_id).map(|r| r.engine_idx) else {
                        continue;
                    };
                    if self.mappings.values().filter(|(_, e)| *e == engine_idx).count() > 1 {
                        eprintln!(
                            "talonsearch-pg-cdc: WARNING — TRUNCATE on relation {rel_id} is not mirrored, because its index also holds other tables; rebuild the index"
                        );
                        continue;
                    }
                    self.flush_pending()?;
                    self.engines[engine_idx].clear()?;
                    self.wal_dirty[engine_idx] = true;
                }
            }
            PgOutputMsg::Other(_) => {}
        }
        Ok(())
    }

    fn extract_engine_and_id(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
    ) -> io::Result<Option<(usize, DocRef)>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        rel.reader.read_id(&rel.layout, |i| cell(tuple, i)).map(|id| Some((rel.engine_idx, id)))
    }

    fn check_soft_delete(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        old_tuple: Option<&[TupleValue]>,
    ) -> io::Result<Option<(usize, DocRef, bool)>> {
        let Some((engine_idx, id)) = self.extract_engine_and_id(rel_id, tuple)? else {
            return Ok(None);
        };
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let deleted = rel.reader.is_deleted(&rel.layout, |i| current_cell(tuple, old_tuple, i));
        Ok(Some((engine_idx, id, deleted)))
    }

    fn lookup_existing_for_toast(&self, engine_idx: usize, id: &DocRef) -> Option<DocInput> {
        if let Some(&idx) = self.pending_idx.get(&(engine_idx, id.id)) {
            return match &self.pending[idx].op {
                DocOp::Upsert(d) if id.names(d) => Some(d.clone()),
                _ => None,
            };
        }
        self.engines[engine_idx].get_refs(std::slice::from_ref(id)).remove(0)
    }

    fn tuple_to_doc(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        old_tuple: Option<&[TupleValue]>,
        toast_lookup_id: Option<&DocRef>,
    ) -> io::Result<Option<DocInput>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let Some((engine_idx, id)) = self.extract_engine_and_id(rel_id, tuple)? else {
            return Ok(None);
        };
        // PostgreSQL omits large values that did not change, unless the old row was logged in full.
        let unchanged = |i: usize| {
            matches!(tuple.get(i), Some(TupleValue::UnchangedToast))
                && !matches!(old_tuple.and_then(|t| t.get(i)), Some(TupleValue::Text(_)))
        };
        let value = |i: usize| current_cell(tuple, old_tuple, i);
        if !rel.reader.any_column(&rel.layout, unchanged) {
            return rel.reader.read_doc(&rel.layout, value).map(Some);
        }
        let kept = self
            .lookup_existing_for_toast(engine_idx, toast_lookup_id.unwrap_or(&id))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "doc id={} has an unchanged TOAST value that cannot be recovered (doc not in index and old tuple absent; use REPLICA IDENTITY FULL or backfill first)",
                        if id.key.is_empty() { id.id.to_string() } else { id.key.clone() }
                    ),
                )
            })
            .and_then(|prev| rel.reader.read_partial(&rel.layout, value, unchanged, &prev));
        match (kept, &self.fetch_row) {
            (Ok(doc), _) => Ok(Some(doc)),
            // The index never held the value, or holds it only as part of a joined field. The
            // row's current state is at least as new as this change.
            (Err(_), Some(fetch)) => {
                let key = value(rel.layout.id_index()).unwrap_or_default();
                fetch(&self.mapping_list[rel.mapping], &rel.reader, &key)
            }
            (Err(e), None) => Err(e),
        }
    }
}

/// A column's new value, or its logged old one when the new row marks it unchanged.
fn current_cell<'a>(
    tuple: &'a [TupleValue],
    old_tuple: Option<&'a [TupleValue]>,
    i: usize,
) -> Option<Cow<'a, str>> {
    if matches!(tuple.get(i), Some(TupleValue::UnchangedToast)) {
        return old_tuple.and_then(|t| cell(t, i));
    }
    cell(tuple, i)
}

fn write_lsn_atomic(path: &Path, lsn: u64) -> io::Result<()> {
    write_atomic_file(path, format_lsn(lsn).as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use talonsearch_core::schema::IndexSchema;

    fn encode_cstr(out: &mut Vec<u8>, s: &str) {
        out.extend_from_slice(s.as_bytes());
        out.push(0);
    }

    fn encode_text_tuple(out: &mut Vec<u8>, cols: &[Option<&str>]) {
        out.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for c in cols {
            match c {
                Some(s) => {
                    out.push(b't');
                    out.extend_from_slice(&(s.len() as u32).to_be_bytes());
                    out.extend_from_slice(s.as_bytes());
                }
                None => out.push(b'n'),
            }
        }
    }

    #[test]
    fn pgoutput_binary_frames_sync_to_engine_and_live_reader_with_lsn_checkpoint() {
        let dir = std::env::temp_dir().join(format!("talon_pg_cdc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let idx_dir = dir.join("articles");
        let ckpt = dir.join("lsn.checkpoint");

        let engine = Arc::new(TalonEngine::create_empty(&idx_dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&idx_dir).unwrap();

        let mapping = TableMapping {
            schema: "public".into(),
            table: "articles".into(),
            id_col: Some("id".into()),
            title_col: Some("title".into()),
            code_col: Some("slug".into()),
            body_col: Some("body".into()),
            tenant_id_col: Some("tenant_id".into()),
            category_col: Some("category".into()),
            status_col: Some("status".into()),
            year_col: Some("year".into()),
            index_dir: None,
            index_schema: None,
            backfill_where: None,
            soft_delete_col: None,
            soft_delete_value: None,
            columns: None,
        };

        let mut proc =
            CdcProcessor::new(Arc::clone(&engine), vec![mapping], Some(ckpt.clone())).unwrap();

        let mut rel = vec![b'R'];
        rel.extend_from_slice(&16384u32.to_be_bytes());
        encode_cstr(&mut rel, "public");
        encode_cstr(&mut rel, "articles");
        rel.push(b'd');
        let cols = ["id", "title", "slug", "body", "tenant_id", "category", "status", "year"];
        rel.extend_from_slice(&(cols.len() as u16).to_be_bytes());
        for col in cols {
            rel.push(0);
            encode_cstr(&mut rel, col);
            rel.extend_from_slice(&25u32.to_be_bytes());
            rel.extend_from_slice(&(-1i32).to_be_bytes());
        }
        proc.apply_raw_message(&rel).unwrap();

        let mut ins = vec![b'I'];
        ins.extend_from_slice(&16384u32.to_be_bytes());
        ins.push(b'N');
        encode_text_tuple(
            &mut ins,
            &[
                Some("42"),
                Some("PostgreSQL Logical Replication Guide"),
                Some("pg-cdc-42"),
                Some(
                    "Stream WAL changes directly into TalonSearch with sub-millisecond freshness.",
                ),
                Some("7"),
                Some("guide"),
                Some("published"),
                Some("2026"),
            ],
        );
        proc.apply_raw_message(&ins).unwrap();

        let target_lsn = parse_lsn("0/16B3748").unwrap();
        let mut commit = vec![b'C', 0u8];
        commit.extend_from_slice(&target_lsn.to_be_bytes());
        commit.extend_from_slice(&target_lsn.to_be_bytes());
        commit.extend_from_slice(&0i64.to_be_bytes());
        proc.apply_raw_message(&commit).unwrap();

        let r1 = reader.search_parsed("replication", 5);
        assert_eq!(r1.hits.len(), 1);
        assert_eq!(r1.hits[0].id, 42);
        assert_eq!(proc.last_lsn(), target_lsn);
        assert_eq!(fs::read_to_string(&ckpt).unwrap(), "0/16B3748");

        let mut upd = vec![b'U'];
        upd.extend_from_slice(&16384u32.to_be_bytes());
        upd.push(b'N');
        encode_text_tuple(
            &mut upd,
            &[
                Some("42"),
                Some("Zero-Latency pgoutput Search Sync"),
                Some("pg-cdc-42"),
                Some("Updated content featuring zstd dictionary compression."),
                Some("7"),
                Some("guide"),
                Some("published"),
                Some("2026"),
            ],
        );
        proc.apply_raw_message(&upd).unwrap();
        assert_eq!(reader.search_parsed("dictionary", 5).hits[0].id, 42);
        assert!(reader.search_parsed("freshness", 5).hits.is_empty());

        let mut del = vec![b'D'];
        del.extend_from_slice(&16384u32.to_be_bytes());
        del.push(b'K');
        encode_text_tuple(&mut del, &[Some("42"), None, None, None, None, None, None, None]);
        proc.apply_raw_message(&del).unwrap();
        assert!(reader.search_parsed("dictionary", 5).hits.is_empty());

        assert_eq!(proc.stats.inserts, 1);
        assert_eq!(proc.stats.updates, 1);
        assert_eq!(proc.stats.deletes, 1);
        assert_eq!(proc.stats.commits, 1);

        // Verify Begin..Commit batching + UnchangedToast preservation on UPDATE!
        let mut begin = vec![b'B'];
        begin.extend_from_slice(&0u64.to_be_bytes());
        begin.extend_from_slice(&0i64.to_be_bytes());
        begin.extend_from_slice(&1u32.to_be_bytes());
        proc.apply_raw_message(&begin).unwrap();

        let mut ins2 = vec![b'I'];
        ins2.extend_from_slice(&16384u32.to_be_bytes());
        ins2.push(b'N');
        encode_text_tuple(
            &mut ins2,
            &[
                Some("99"),
                Some("Original Toast Title"),
                Some("toast-99"),
                Some("Preserved toasted body keyword xylophone99."),
                Some("7"),
                Some("guide"),
                Some("draft"),
                Some("2026"),
            ],
        );
        proc.apply_raw_message(&ins2).unwrap();
        // Not visible before Commit!
        assert!(reader.search_parsed("xylophone99", 5).hits.is_empty());

        let commit2_lsn = parse_lsn("0/16B3800").unwrap();
        let mut c2 = vec![b'C', 0u8];
        c2.extend_from_slice(&commit2_lsn.to_be_bytes());
        c2.extend_from_slice(&commit2_lsn.to_be_bytes());
        c2.extend_from_slice(&0i64.to_be_bytes());
        proc.apply_raw_message(&c2).unwrap();
        assert_eq!(reader.search_parsed("xylophone99", 5).hits[0].id, 99);

        // Now send UPDATE with UnchangedToast ('u') on body column!
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 16384,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("99".into()),
                TupleValue::Text("Updated Toast Title".into()),
                TupleValue::Text("toast-99".into()),
                TupleValue::UnchangedToast,
                TupleValue::Text("7".into()),
                TupleValue::Text("guide".into()),
                TupleValue::Text("published".into()),
                TupleValue::Text("2026".into()),
            ],
        })
        .unwrap();
        assert_eq!(reader.search_parsed("xylophone99", 5).hits[0].id, 99);

        // Malformed tenant_id/year must fail loudly instead of coercing to tenant 0!
        let bad_tenant = proc.apply_message(PgOutputMsg::Insert {
            rel_id: 16384,
            tuple: vec![
                TupleValue::Text("101".into()),
                TupleValue::Text("Bad Tenant".into()),
                TupleValue::Text("c".into()),
                TupleValue::Text("b".into()),
                TupleValue::Text("not-a-number".into()),
                TupleValue::Text("guide".into()),
                TupleValue::Text("active".into()),
                TupleValue::Text("2026".into()),
            ],
        });
        assert!(bad_tenant.is_err());

        // Unrecoverable UnchangedToast (unknown doc id + no old_tuple) must fail loudly!
        let bad_toast = proc.apply_message(PgOutputMsg::Update {
            rel_id: 16384,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("99999".into()),
                TupleValue::Text("Missing Toast".into()),
                TupleValue::Text("c".into()),
                TupleValue::UnchangedToast,
                TupleValue::Text("7".into()),
                TupleValue::Text("guide".into()),
                TupleValue::Text("active".into()),
                TupleValue::Text("2026".into()),
            ],
        });
        assert!(bad_toast.is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_table_isolation_and_soft_delete_rules() {
        let dir = std::env::temp_dir().join(format!("talon_pg_cdc_multi_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let pages_dir = dir.join("pages");
        let users_dir = dir.join("users");
        let ckpt = dir.join("lsn.checkpoint");

        let pages_eng =
            Arc::new(TalonEngine::create_empty(&pages_dir, IndexSchema::default()).unwrap());
        let users_eng =
            Arc::new(TalonEngine::create_empty(&users_dir, IndexSchema::default()).unwrap());
        let pages_reader = TalonEngine::open_read_only_live(&pages_dir).unwrap();
        let users_reader = TalonEngine::open_read_only_live(&users_dir).unwrap();

        let pages_map = TableMapping {
            schema: "public".into(),
            table: "pages".into(),
            id_col: Some("id".into()),
            title_col: Some("title".into()),
            code_col: None,
            body_col: None,
            tenant_id_col: None,
            category_col: None,
            status_col: None,
            year_col: None,
            index_dir: Some("pages".into()),
            index_schema: None,
            backfill_where: Some("del = false".into()),
            soft_delete_col: Some("del".into()),
            soft_delete_value: None,
            columns: None,
        };
        let users_map = TableMapping {
            schema: "public".into(),
            table: "users".into(),
            id_col: Some("id".into()),
            title_col: Some("title".into()),
            code_col: None,
            body_col: None,
            tenant_id_col: None,
            category_col: None,
            status_col: None,
            year_col: None,
            index_dir: Some("users".into()),
            index_schema: None,
            backfill_where: Some("del = false".into()),
            soft_delete_col: Some("del".into()),
            soft_delete_value: Some("t".into()),
            columns: None,
        };

        let mut proc = CdcProcessor::new_multi(
            vec![(pages_map, Arc::clone(&pages_eng)), (users_map, Arc::clone(&users_eng))],
            Some(ckpt.clone()),
        )
        .unwrap();

        let make_rel = |rel_id: u32, name: &str| {
            let mut rel = vec![b'R'];
            rel.extend_from_slice(&rel_id.to_be_bytes());
            encode_cstr(&mut rel, "public");
            encode_cstr(&mut rel, name);
            rel.push(b'd');
            let cols = ["id", "title", "del"];
            rel.extend_from_slice(&(cols.len() as u16).to_be_bytes());
            for col in cols {
                rel.push(0);
                encode_cstr(&mut rel, col);
                rel.extend_from_slice(&25u32.to_be_bytes());
                rel.extend_from_slice(&(-1i32).to_be_bytes());
            }
            rel
        };
        proc.apply_raw_message(&make_rel(100, "pages")).unwrap();
        proc.apply_raw_message(&make_rel(200, "users")).unwrap();

        // Insert colliding PK id=1 in BOTH tables in one transaction, plus a soft-deleted row id=2.
        proc.apply_message(PgOutputMsg::Begin { final_lsn: 0, commit_ts_us: 0, xid: 1 }).unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 100,
            tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("About Campus Page".into()),
                TupleValue::Text("f".into()),
            ],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 100,
            tuple: vec![
                TupleValue::Text("2".into()),
                TupleValue::Text("Deleted Draft Page".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        proc.apply_message(PgOutputMsg::Insert {
            rel_id: 200,
            tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("Alicia Vanderbilt".into()),
                TupleValue::Text("f".into()),
            ],
        })
        .unwrap();
        let lsn1 = parse_lsn("0/2000100").unwrap();
        proc.apply_message(PgOutputMsg::Commit {
            flags: 0,
            commit_lsn: lsn1,
            end_lsn: lsn1,
            commit_ts_us: 0,
        })
        .unwrap();

        // Both indexes hold independent id=1 docs; soft-deleted id=2 was never indexed.
        assert_eq!(pages_reader.search_parsed("campus", 5).hits.len(), 1);
        assert!(pages_reader.search_parsed("deleted", 5).hits.is_empty());
        assert!(pages_reader.search_parsed("vanderbilt", 5).hits.is_empty());
        assert_eq!(users_reader.search_parsed("vanderbilt", 5).hits.len(), 1);
        assert!(users_reader.search_parsed("campus", 5).hits.is_empty());
        assert_eq!(fs::read_to_string(&ckpt).unwrap(), "0/2000100");

        // Flip pages.id=1 to del='t' via UPDATE -> must emit Delete(1) in pages without touching users.id=1.
        proc.apply_message(PgOutputMsg::Update {
            rel_id: 100,
            old_tuple: None,
            new_tuple: vec![
                TupleValue::Text("1".into()),
                TupleValue::Text("About Campus Page".into()),
                TupleValue::Text("t".into()),
            ],
        })
        .unwrap();
        assert!(pages_reader.search_parsed("campus", 5).hits.is_empty());
        assert_eq!(users_reader.search_parsed("vanderbilt", 5).hits.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }
}
