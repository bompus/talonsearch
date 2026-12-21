pub mod pgoutput;
pub mod wire;

use crate::pgoutput::{decode_pgoutput, format_lsn, parse_lsn, PgOutputMsg, TupleValue};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use talonsearch_core::doc::DocInput;
use talonsearch_core::schema::IndexSchema;
use talonsearch_core::TalonEngine;

/// Column mapping from one PostgreSQL table (`schema.table`) to TalonSearch `DocInput` fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableMapping {
    pub schema: String,
    pub table: String,
    pub id_col: String,
    pub title_col: String,
    #[serde(default)]
    pub code_col: Option<String>,
    #[serde(default)]
    pub body_col: Option<String>,
    #[serde(default)]
    pub tenant_id_col: Option<String>,
    #[serde(default)]
    pub category_col: Option<String>,
    #[serde(default)]
    pub status_col: Option<String>,
    #[serde(default)]
    pub year_col: Option<String>,
    /// Optional per-table index directory (relative to `--index-dir` or absolute) so independent
    /// table primary keys never collide inside one TalonSearch index.
    #[serde(default)]
    pub index_dir: Option<String>,
    /// Optional per-table `IndexSchema` used when creating a new per-table index directory.
    #[serde(default)]
    pub index_schema: Option<IndexSchema>,
    /// Optional SQL predicate appended as `WHERE (<expr>)` to `COPY` backfill queries.
    #[serde(default)]
    pub backfill_where: Option<String>,
    /// Optional soft-delete flag column: skipped on backfill/insert, emits `Delete` on update.
    #[serde(default)]
    pub soft_delete_col: Option<String>,
    /// Column text value indicating a soft-deleted row (defaults to `"t"` for PG booleans).
    #[serde(default)]
    pub soft_delete_value: Option<String>,
}

/// Pre-resolved O(1) column indices and target engine index for a mapped PostgreSQL relation.
#[derive(Debug, Clone)]
struct ResolvedRelation {
    engine_idx: usize,
    id: usize,
    title: usize,
    code: Option<usize>,
    body: Option<usize>,
    tenant_id: Option<usize>,
    category: Option<usize>,
    status: Option<usize>,
    year: Option<usize>,
    soft_delete: Option<usize>,
    soft_delete_value: String,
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
    Delete(u64),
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
    mappings: FxHashMap<String, (TableMapping, usize)>,
    mapping_list: Vec<TableMapping>,
    relations: FxHashMap<u32, ResolvedRelation>,
    checkpoint_path: Option<PathBuf>,
    in_tx: bool,
    pending: Vec<PendingOp>,
    /// Maps `(engine_idx, doc_id) -> last index in `pending`` for O(1) TOAST lookups inside large transactions.
    pending_idx: FxHashMap<(usize, u64), usize>,
    wal_dirty: Vec<bool>,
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
            map.insert(format!("{}.{}", m.schema, m.table), (m.clone(), engine_idx));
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
            stats: CdcStats { last_lsn, ..CdcStats::default() },
        })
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
        let mut deletes: Vec<u64> = Vec::new();
        let flush_run = |eng_idx: usize,
                         engines: &[Arc<TalonEngine>],
                         wal_dirty: &mut [bool],
                         upserts: &mut Vec<DocInput>,
                         deletes: &mut Vec<u64>|
         -> io::Result<()> {
            if !deletes.is_empty() {
                engines[eng_idx].delete_batch_live(deletes)?;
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
                        self.engines[engine_idx].delete_batch_live(&deletes)?;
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
                DocOp::Delete(id) => *id,
            };
            let idx = self.pending.len();
            self.pending.push(PendingOp { engine_idx, op });
            self.pending_idx.insert((engine_idx, doc_id), idx);
            return Ok(());
        }
        match op {
            DocOp::Upsert(doc) => self.engines[engine_idx].upsert_live(doc)?,
            DocOp::Delete(id) => self.engines[engine_idx].delete_live(id)?,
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
                if let Some((map, engine_idx)) = self.mappings.get(&key) {
                    let engine_idx = *engine_idx;
                    let find = |col: &str| columns.iter().position(|c| c.name == col);
                    let id = find(&map.id_col).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("relation {key} is missing mapped id_col '{}'", map.id_col),
                        )
                    })?;
                    let title = find(&map.title_col).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "relation {key} is missing mapped title_col '{}'",
                                map.title_col
                            ),
                        )
                    })?;
                    let resolve_opt =
                        |opt: &Option<String>, label: &str| -> io::Result<Option<usize>> {
                            let Some(col) = opt.as_deref() else {
                                return Ok(None);
                            };
                            find(col).map(Some).ok_or_else(|| {
                                io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!("relation {key} is missing mapped {label} '{col}'"),
                                )
                            })
                        };
                    self.relations.insert(
                        rel_id,
                        ResolvedRelation {
                            engine_idx,
                            id,
                            title,
                            code: resolve_opt(&map.code_col, "code_col")?,
                            body: resolve_opt(&map.body_col, "body_col")?,
                            tenant_id: resolve_opt(&map.tenant_id_col, "tenant_id_col")?,
                            category: resolve_opt(&map.category_col, "category_col")?,
                            status: resolve_opt(&map.status_col, "status_col")?,
                            year: resolve_opt(&map.year_col, "year_col")?,
                            soft_delete: resolve_opt(&map.soft_delete_col, "soft_delete_col")?,
                            soft_delete_value: map
                                .soft_delete_value
                                .clone()
                                .unwrap_or_else(|| "t".to_owned()),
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
                            changed_old_id,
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
                eprintln!(
                    "talonsearch-pg-cdc: WARNING — TRUNCATE on relation IDs {rel_ids:?} is not mirrored automatically (truncates={}); rebuild or re-backfill the index",
                    self.stats.truncates
                );
            }
            PgOutputMsg::Other(_) => {}
        }
        Ok(())
    }

    fn extract_engine_and_id(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
    ) -> io::Result<Option<(usize, u64)>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        match tuple.get(rel.id) {
            Some(TupleValue::Text(s)) => s.parse::<u64>().map(|id| Some((rel.engine_idx, id))).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("mapped id_col value {s:?} is not an unsigned 64-bit integer (UUID/string PKs are not supported)"),
                )
            }),
            other => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("mapped id_col missing or non-text value ({other:?})"),
            )),
        }
    }

    fn check_soft_delete(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        old_tuple: Option<&[TupleValue]>,
    ) -> io::Result<Option<(usize, u64, bool)>> {
        let Some((engine_idx, id)) = self.extract_engine_and_id(rel_id, tuple)? else {
            return Ok(None);
        };
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let is_deleted = match rel.soft_delete {
            None => false,
            Some(sd_idx) => match tuple.get(sd_idx) {
                Some(TupleValue::Text(s)) => s == &rel.soft_delete_value,
                Some(TupleValue::UnchangedToast) => {
                    matches!(
                        old_tuple.and_then(|t| t.get(sd_idx)),
                        Some(TupleValue::Text(s)) if s == &rel.soft_delete_value
                    )
                }
                _ => false,
            },
        };
        Ok(Some((engine_idx, id, is_deleted)))
    }

    fn lookup_existing_for_toast(&self, engine_idx: usize, id: u64) -> Option<DocInput> {
        if let Some(&idx) = self.pending_idx.get(&(engine_idx, id)) {
            return match &self.pending[idx].op {
                DocOp::Upsert(d) => Some(d.clone()),
                DocOp::Delete(_) => None,
            };
        }
        self.engines[engine_idx].get_doc(id)
    }

    fn tuple_to_doc(
        &self,
        rel_id: u32,
        tuple: &[TupleValue],
        old_tuple: Option<&[TupleValue]>,
        toast_lookup_id: Option<u64>,
    ) -> io::Result<Option<DocInput>> {
        let Some(rel) = self.relations.get(&rel_id) else {
            return Ok(None);
        };
        let Some((engine_idx, id)) = self.extract_engine_and_id(rel_id, tuple)? else {
            return Ok(None);
        };
        let has_toast = tuple.iter().any(|v| matches!(v, TupleValue::UnchangedToast));
        let prev_doc = if has_toast {
            self.lookup_existing_for_toast(engine_idx, toast_lookup_id.unwrap_or(id))
        } else {
            None
        };

        let field_str = |idx: usize,
                         col_name: &str,
                         fallback: fn(&DocInput) -> &str|
         -> io::Result<String> {
            match tuple.get(idx) {
                Some(TupleValue::Text(s)) => Ok(s.clone()),
                Some(TupleValue::UnchangedToast) => {
                    if let Some(Some(TupleValue::Text(old_s))) = old_tuple.map(|t| t.get(idx)) {
                        Ok(old_s.clone())
                    } else if let Some(ref prev) = prev_doc {
                        Ok(fallback(prev).to_owned())
                    } else {
                        Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "unchanged TOAST value in column '{col_name}' for doc id={id} cannot be recovered (doc not in index and old tuple absent; use REPLICA IDENTITY FULL or backfill first)"
                                ),
                            ))
                    }
                }
                _ => Ok(String::new()),
            }
        };

        let parse_opt_u32 = |opt_idx: Option<usize>, col_name: &str| -> io::Result<u32> {
            let Some(i) = opt_idx else {
                return Ok(0);
            };
            match tuple.get(i) {
                None | Some(TupleValue::Null) => Ok(0),
                Some(TupleValue::Text(s)) if s.is_empty() => Ok(0),
                Some(TupleValue::Text(s)) => s.parse::<u32>().map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("mapped {col_name} value {s:?} for doc id={id} is not a valid u32"),
                    )
                }),
                Some(TupleValue::UnchangedToast) => {
                    if let Some(Some(TupleValue::Text(old_s))) = old_tuple.map(|t| t.get(i)) {
                        if old_s.is_empty() {
                            return Ok(0);
                        }
                        old_s.parse::<u32>().map_err(|_| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "mapped {col_name} old value {old_s:?} for doc id={id} is not a valid u32"
                                ),
                            )
                        })
                    } else if let Some(ref prev) = prev_doc {
                        Ok(if col_name == "tenant_id" { prev.tenant_id } else { prev.year })
                    } else {
                        Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "unchanged TOAST value in column '{col_name}' for doc id={id} cannot be recovered"
                            ),
                        ))
                    }
                }
            }
        };

        let title = field_str(rel.title, "title", |d| &d.title)?;
        let code = match rel.code {
            Some(i) => field_str(i, "code", |d| &d.code)?,
            None => String::new(),
        };
        let body = match rel.body {
            Some(i) => field_str(i, "body", |d| &d.body)?,
            None => String::new(),
        };
        let category = match rel.category {
            Some(i) => field_str(i, "category", |d| &d.category)?,
            None => String::new(),
        };
        let status = match rel.status {
            Some(i) => field_str(i, "status", |d| &d.status)?,
            None => String::new(),
        };
        let tenant_id = parse_opt_u32(rel.tenant_id, "tenant_id")?;
        let year = parse_opt_u32(rel.year, "year")?;

        Ok(Some(DocInput { id, tenant_id, category, status, year, code, title, body }))
    }
}

fn write_lsn_atomic(path: &Path, lsn: u64) -> io::Result<()> {
    let tmp = path.with_extension("checkpoint.tmp");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(format_lsn(lsn).as_bytes())?;
        f.sync_data()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(d) = File::open(parent) {
            let _ = d.sync_all();
        }
    }
    Ok(())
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
            id_col: "id".into(),
            title_col: "title".into(),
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
            id_col: "id".into(),
            title_col: "title".into(),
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
        };
        let users_map = TableMapping {
            schema: "public".into(),
            table: "users".into(),
            id_col: "id".into(),
            title_col: "title".into(),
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
