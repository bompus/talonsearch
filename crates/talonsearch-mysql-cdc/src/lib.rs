pub mod binlog;
mod values;
pub mod wire;

use crate::binlog::{BinlogDecoder, BinlogEvent, EventHeader, RowValue, TableMapInfo};
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use talonsearch_cdc_common::ops::{apply_in_order, DocOp, PendingOp};
use talonsearch_cdc_common::write_atomic_file;
pub use talonsearch_cdc_common::TableMapping;
use talonsearch_cdc_common::{Column, ColumnKind, RowLayout, RowReader};
use talonsearch_core::doc::DocInput;
use talonsearch_core::mapping::DocRef;
use talonsearch_core::TalonEngine;

/// Durable binlog replication checkpoint persisted atomically after WAL fsync.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BinlogCheckpoint {
    pub file: String,
    pub pos: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gtid: Option<String>,
}

/// A mapped table: where its rows go and how to read them.
#[derive(Debug, Clone)]
struct ResolvedTable {
    engine_idx: usize,
    reader: Arc<RowReader>,
    layout: RowLayout,
}

/// How the error starts when a change does not fit the columns that the server had at the start.
pub const SCHEMA_DRIFT: &str = "schema drift detected on";
/// A restart alone would keep what was indexed from the columns before the change, and a copy into an
/// index that is kept would leave rows in it that were deleted in the meantime.
const AFTER_DRIFT: &str = "to go on with talonsearch-mysql-cdc, move its checkpoint and the indexes it is for away, and copy the tables again with --backfill, giving each index the settings of its old schema.json (--schema, or index_schema in the mapping); then restart the programs that read them";

/// JSON kind of a MySQL column type byte.
pub(crate) const fn mysql_kind(type_byte: u8) -> ColumnKind {
    match type_byte {
        0..=5 | 8 | 9 | 13 | 246 => ColumnKind::Number,
        245 => ColumnKind::Json,
        _ => ColumnKind::Text,
    }
}

/// JSON kind of a column from its `INFORMATION_SCHEMA` `DATA_TYPE`.
pub fn mysql_kind_by_name(data_type: &str) -> ColumnKind {
    match data_type.to_ascii_lowercase().as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal" | "float"
        | "double" | "year" => ColumnKind::Number,
        "json" => ColumnKind::Json,
        _ => ColumnKind::Text,
    }
}

/// The type bytes that a binlog can have for a column, from its `INFORMATION_SCHEMA` `COLUMN_TYPE`.
/// Empty for a type that is not listed here.
fn binlog_types(column_type: &str) -> &'static [u8] {
    let name = column_type.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or_default();
    match name.to_ascii_lowercase().as_str() {
        "tinyint" => &[1],
        "smallint" => &[2],
        "int" => &[3],
        "float" => &[4],
        "double" => &[5],
        "timestamp" => &[7, 17],
        "bigint" => &[8],
        "mediumint" => &[9],
        "date" => &[10, 14],
        "time" => &[11, 19],
        "datetime" => &[12, 18],
        "year" => &[13],
        "bit" => &[16],
        "decimal" => &[0, 246],
        // 140 and 141 are MariaDB's compressed columns.
        "varchar" | "varbinary" => &[15, 141, 253],
        "char" | "binary" | "enum" | "set" => &[247, 248, 254],
        "tinytext" | "text" | "mediumtext" | "longtext" | "tinyblob" | "blob" | "mediumblob"
        | "longblob" => &[140, 249, 250, 251, 252],
        "json" => &[245],
        _ => &[],
    }
}

fn cell(row: &[RowValue], i: usize) -> Option<Cow<'_, str>> {
    row.get(i).and_then(RowValue::as_text)
}

#[derive(Debug, Default)]
pub struct CdcStats {
    pub inserts: u64,
    pub updates: u64,
    pub deletes: u64,
    pub commits: u64,
    pub backfilled: u64,
    pub truncates: u64,
    pub rotates: u64,
}

/// Stateful MySQL/MariaDB Binlog v4 consumer routing committed row events into one or more
/// `TalonEngine` instances, with per-transaction batching, soft-delete handling, and atomic
/// WAL-synced binlog checkpoint persistence.
pub struct MysqlCdcProcessor {
    engines: Vec<Arc<TalonEngine>>,
    mappings: FxHashMap<String, (Arc<RowReader>, usize)>,
    mapping_list: Vec<TableMapping>,
    /// External column lists (`schema.table` -> ordered column names) populated from `INFORMATION_SCHEMA`.
    table_columns: FxHashMap<String, Vec<String>>,
    /// The `COLUMN_TYPE` of each of those columns, when the server gave it, and its `binlog_types`.
    table_types: FxHashMap<String, Vec<(String, &'static [u8])>>,
    resolved: FxHashMap<u64, ResolvedTable>,
    pub decoder: BinlogDecoder,
    checkpoint_path: Option<PathBuf>,
    checkpoint: BinlogCheckpoint,
    current_file: String,
    current_gtid: Option<String>,
    in_tx: bool,
    pending: Vec<PendingOp>,
    wal_dirty: Vec<bool>,
    pub stats: CdcStats,
}

impl std::fmt::Debug for MysqlCdcProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlCdcProcessor")
            .field("engines", &self.engines.len())
            .field("checkpoint", &self.checkpoint)
            .field("in_tx", &self.in_tx)
            .field("pending", &self.pending.len())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl MysqlCdcProcessor {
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

    /// Creates a multi-table processor where each `TableMapping` routes to its own `TalonEngine`.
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
        let mut table_columns = FxHashMap::default();
        for (m, eng) in entries {
            let engine_idx = if let Some(idx) = engines.iter().position(|e| Arc::ptr_eq(e, &eng)) {
                idx
            } else {
                let idx = engines.len();
                engines.push(eng);
                idx
            };
            let key = format!("{}.{}", m.schema, m.table);
            if let Some(ref cols) = m.columns {
                table_columns.insert(key.clone(), cols.clone());
            }
            let reader = Arc::new(RowReader::for_table(&m, &engines[engine_idx], "1")?);
            map.insert(key, (reader, engine_idx));
            mapping_list.push(m);
        }
        let checkpoint = if let Some(ref p) = checkpoint_path {
            if p.exists() {
                let raw = fs::read_to_string(p)?;
                serde_json::from_str::<BinlogCheckpoint>(&raw).map_err(|e| {
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("corrupt binlog checkpoint in {}: {e}", p.display()),
                    )
                })?
            } else {
                BinlogCheckpoint::default()
            }
        } else {
            BinlogCheckpoint::default()
        };
        let current_file = checkpoint.file.clone();
        let current_gtid = checkpoint.gtid.clone();
        let wal_dirty = vec![false; engines.len()];
        let mut decoder = BinlogDecoder::new();
        let tracked: FxHashSet<String> = map.keys().cloned().collect();
        decoder.set_tracked_tables(tracked);
        Ok(Self {
            engines,
            mappings: map,
            mapping_list,
            table_columns,
            table_types: FxHashMap::default(),
            resolved: FxHashMap::default(),
            decoder,
            checkpoint_path,
            checkpoint,
            current_file,
            current_gtid,
            in_tx: false,
            pending: Vec::new(),
            wal_dirty,
            stats: CdcStats::default(),
        })
    }

    pub fn checkpoint(&self) -> &BinlogCheckpoint {
        &self.checkpoint
    }

    pub const fn is_idle(&self) -> bool {
        !self.in_tx && self.pending.is_empty()
    }

    pub fn engine(&self) -> &Arc<TalonEngine> {
        &self.engines[0]
    }

    pub fn engine_for_table(&self, schema: &str, table: &str) -> Option<&Arc<TalonEngine>> {
        let key = format!("{schema}.{table}");
        self.mappings.get(&key).map(|(_, idx)| &self.engines[*idx])
    }

    pub(crate) fn reader_for_table(&self, schema: &str, table: &str) -> Option<Arc<RowReader>> {
        self.mappings.get(&format!("{schema}.{table}")).map(|(r, _)| Arc::clone(r))
    }

    /// Column names of a table, once read from the server or given in its mapping.
    pub(crate) fn columns_of(&self, schema: &str, table: &str) -> Option<&[String]> {
        self.table_columns.get(&format!("{schema}.{table}")).map(Vec::as_slice)
    }

    pub fn engines(&self) -> &[Arc<TalonEngine>] {
        &self.engines
    }

    pub fn mappings(&self) -> &[TableMapping] {
        &self.mapping_list
    }

    /// Registers ordered column names and types (`COLUMN_TYPE`), unsigned flags, and optional ENUM labels for `schema.table`.
    pub fn set_table_metadata(
        &mut self,
        schema: &str,
        table: &str,
        columns: Vec<String>,
        column_types: Vec<String>,
        unsigned_flags: Vec<bool>,
        enum_labels: Vec<Option<Vec<String>>>,
    ) {
        self.table_columns.insert(format!("{schema}.{table}"), columns);
        let types = column_types.into_iter().map(|t| {
            let types = binlog_types(&t);
            (t, types)
        });
        self.table_types.insert(format!("{schema}.{table}"), types.collect());
        self.decoder.set_table_unsigned(schema, table, unsigned_flags);
        self.decoder.set_table_enums(schema, table, enum_labels);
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

    /// Fsyncs every dirty engine's WAL before atomically persisting the new binlog checkpoint.
    pub fn record_checkpoint(&mut self, ckpt: BinlogCheckpoint) -> io::Result<()> {
        if ckpt.file.is_empty() || ckpt.pos == 0 {
            return Ok(());
        }
        for (idx, dirty) in self.wal_dirty.iter_mut().enumerate() {
            if *dirty {
                self.engines[idx].sync_wal()?;
                *dirty = false;
            }
        }
        self.current_file.clone_from(&ckpt.file);
        self.current_gtid.clone_from(&ckpt.gtid);
        self.checkpoint = ckpt;
        if let Some(ref p) = self.checkpoint_path {
            write_checkpoint_atomic(p, &self.checkpoint)?;
        }
        Ok(())
    }

    /// Decodes and applies one raw Binlog v4 event frame (starting at the 19-byte event header).
    pub fn apply_raw_event(&mut self, frame: &[u8]) -> io::Result<()> {
        let (header, ev) = self
            .decoder
            .decode_event(frame)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.apply_event(&header, ev)
    }

    pub fn apply_event(&mut self, header: &EventHeader, ev: BinlogEvent) -> io::Result<()> {
        match ev {
            BinlogEvent::FormatDescription { .. } | BinlogEvent::Ignored { .. } => {}
            BinlogEvent::Rotate { next_position, next_file } => {
                if !next_file.is_empty() {
                    self.current_file.clone_from(&next_file);
                    self.stats.rotates += 1;
                    // Real rotation (non-zero timestamp) outside an active transaction advances checkpoint.
                    if header.timestamp != 0 && self.is_idle() && next_position > 0 {
                        let ckpt = BinlogCheckpoint {
                            file: next_file,
                            pos: next_position,
                            gtid: self.current_gtid.clone(),
                        };
                        self.record_checkpoint(ckpt)?;
                    }
                }
            }
            BinlogEvent::Gtid { gtid, starts_tx } => {
                self.current_gtid = Some(gtid);
                if starts_tx {
                    self.in_tx = true;
                    self.pending.clear();
                }
            }
            BinlogEvent::Query { schema, query } => {
                let trimmed = query.trim();
                if trimmed.eq_ignore_ascii_case("BEGIN") {
                    self.in_tx = true;
                    self.pending.clear();
                } else if trimmed.eq_ignore_ascii_case("COMMIT") {
                    self.commit_tx(u64::from(header.next_position))?;
                } else if trimmed.eq_ignore_ascii_case("ROLLBACK") {
                    self.in_tx = false;
                    self.pending.clear();
                } else if trimmed.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("TRUNCATE")) {
                    self.stats.truncates += 1;
                    self.apply_truncate(&schema, trimmed)?;
                }
            }
            BinlogEvent::Xid { .. } => {
                self.commit_tx(u64::from(header.next_position))?;
            }
            BinlogEvent::TableMap(tm) => {
                self.resolve_table_map(&tm)?;
            }
            BinlogEvent::WriteRows { table_id, rows } => {
                for row in &rows {
                    if let Some((engine_idx, is_del)) = self.check_soft_delete(table_id, row) {
                        if !is_del {
                            if let Some(doc) = self.row_to_doc(table_id, row)? {
                                self.apply_or_queue(engine_idx, DocOp::Upsert(doc))?;
                                self.stats.inserts += 1;
                            }
                        }
                    }
                }
                if !self.in_tx && header.next_position > 0 && !self.current_file.is_empty() {
                    self.record_checkpoint(BinlogCheckpoint {
                        file: self.current_file.clone(),
                        pos: u64::from(header.next_position),
                        gtid: self.current_gtid.clone(),
                    })?;
                }
            }
            BinlogEvent::UpdateRows { table_id, rows } => {
                for (before, after) in &rows {
                    let old_id = self.extract_engine_and_id(table_id, before)?.map(|(_, id)| id);
                    let new_pair = self.extract_engine_and_id(table_id, after)?;
                    if let Some((engine_idx, new_id)) = new_pair {
                        let pk_changed = old_id.as_ref().is_some_and(|oid| *oid != new_id);
                        let is_del =
                            self.check_soft_delete(table_id, after).is_some_and(|(_, d)| d);
                        if is_del {
                            if pk_changed {
                                self.apply_or_queue(engine_idx, DocOp::Delete(old_id.unwrap()))?;
                            }
                            self.apply_or_queue(engine_idx, DocOp::Delete(new_id))?;
                            self.stats.deletes += 1;
                        } else {
                            if pk_changed {
                                self.apply_or_queue(engine_idx, DocOp::Delete(old_id.unwrap()))?;
                            }
                            if let Some(doc) = self.row_to_doc(table_id, after)? {
                                self.apply_or_queue(engine_idx, DocOp::Upsert(doc))?;
                                self.stats.updates += 1;
                            }
                        }
                    }
                }
                if !self.in_tx && header.next_position > 0 && !self.current_file.is_empty() {
                    self.record_checkpoint(BinlogCheckpoint {
                        file: self.current_file.clone(),
                        pos: u64::from(header.next_position),
                        gtid: self.current_gtid.clone(),
                    })?;
                }
            }
            BinlogEvent::DeleteRows { table_id, rows } => {
                for row in &rows {
                    if let Some((engine_idx, id)) = self.extract_engine_and_id(table_id, row)? {
                        self.apply_or_queue(engine_idx, DocOp::Delete(id))?;
                        self.stats.deletes += 1;
                    }
                }
                if !self.in_tx && header.next_position > 0 && !self.current_file.is_empty() {
                    self.record_checkpoint(BinlogCheckpoint {
                        file: self.current_file.clone(),
                        pos: u64::from(header.next_position),
                        gtid: self.current_gtid.clone(),
                    })?;
                }
            }
            BinlogEvent::Heartbeat => {
                if self.is_idle() && header.next_position > 0 && !self.current_file.is_empty() {
                    self.record_checkpoint(BinlogCheckpoint {
                        file: self.current_file.clone(),
                        pos: u64::from(header.next_position),
                        gtid: self.current_gtid.clone(),
                    })?;
                }
            }
        }
        Ok(())
    }

    fn apply_truncate(&mut self, schema: &str, sql: &str) -> io::Result<()> {
        let Some((db, name)) = truncate_target(sql) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot tell which table this empties: {sql}"),
            ));
        };
        let key = format!("{}.{name}", db.as_deref().unwrap_or(schema));
        let Some(engine_idx) = self.mappings.get(&key).map(|(_, e)| *e) else {
            return Ok(());
        };
        if self.mappings.values().filter(|(_, e)| *e == engine_idx).count() > 1 {
            eprintln!(
                "talonsearch-mysql-cdc: TRUNCATE on {key} is not mirrored, because its index also holds other tables; rebuild the index"
            );
            return Ok(());
        }
        self.flush_pending()?;
        self.engines[engine_idx].clear()?;
        self.wal_dirty[engine_idx] = true;
        Ok(())
    }

    fn commit_tx(&mut self, next_pos: u64) -> io::Result<()> {
        self.flush_pending()?;
        self.in_tx = false;
        self.stats.commits += 1;
        if next_pos > 0 && !self.current_file.is_empty() {
            let ckpt = BinlogCheckpoint {
                file: self.current_file.clone(),
                pos: next_pos,
                gtid: self.current_gtid.clone(),
            };
            self.record_checkpoint(ckpt)?;
        }
        Ok(())
    }

    fn resolve_table_map(&mut self, tm: &TableMapInfo) -> io::Result<()> {
        // Always drop any stale resolution for a reused table_id before checking mappings.
        self.resolved.remove(&tm.table_id);
        let key = format!("{}.{}", tm.schema, tm.table);
        let Some((reader, engine_idx)) = self.mappings.get(&key) else {
            return Ok(());
        };
        let engine_idx = *engine_idx;
        let cols_slice: &[String] = if let Some(ref names) = tm.column_names {
            names.as_slice()
        } else if let Some(names) = self.table_columns.get(&key) {
            if names.len() != tm.column_types.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "{SCHEMA_DRIFT} {key}: binlog TABLE_MAP has {} columns but cached metadata has {} ({AFTER_DRIFT})",
                        tm.column_types.len(),
                        names.len()
                    ),
                ));
            }
            // Without names in the binlog, only a type can show that a position has another column.
            let known = self.table_types.get(&key).map_or(&[][..], Vec::as_slice);
            for ((name, (known, types)), &sent) in names.iter().zip(known).zip(&tm.column_types) {
                if !types.is_empty() && !types.contains(&sent) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "{SCHEMA_DRIFT} {key}: column {name} is {known}, but the binlog has type {sent} in its place ({AFTER_DRIFT})"
                        ),
                    ));
                }
            }
            names.as_slice()
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "table {key} has no column metadata (enable binlog_row_metadata=FULL, connect via wire backfill/introspection, or provide `columns` in TableMapping)"
                ),
            ));
        };
        let have: Vec<Column> = cols_slice
            .iter()
            .enumerate()
            .map(|(i, name)| Column {
                name: name.clone(),
                kind: tm.column_types.get(i).map_or(ColumnKind::Text, |t| mysql_kind(*t)),
            })
            .collect();
        let layout = reader.layout(&format!("table {key}"), &have, true)?;
        self.resolved
            .insert(tm.table_id, ResolvedTable { engine_idx, reader: Arc::clone(reader), layout });
        Ok(())
    }

    fn flush_pending(&mut self) -> io::Result<()> {
        apply_in_order(&self.engines, &mut self.wal_dirty, self.pending.drain(..))
    }

    fn apply_or_queue(&mut self, engine_idx: usize, op: DocOp) -> io::Result<()> {
        if self.in_tx {
            self.pending.push(PendingOp { engine_idx, op });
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

    fn check_soft_delete(&self, table_id: u64, row: &[RowValue]) -> Option<(usize, bool)> {
        let t = self.resolved.get(&table_id)?;
        Some((t.engine_idx, t.reader.is_deleted(&t.layout, |i| cell(row, i))))
    }

    fn extract_engine_and_id(
        &self,
        table_id: u64,
        row: &[RowValue],
    ) -> io::Result<Option<(usize, DocRef)>> {
        let Some(t) = self.resolved.get(&table_id) else {
            return Ok(None);
        };
        t.reader.read_id(&t.layout, |i| cell(row, i)).map(|id| Some((t.engine_idx, id)))
    }

    fn row_to_doc(&self, table_id: u64, row: &[RowValue]) -> io::Result<Option<DocInput>> {
        let Some(t) = self.resolved.get(&table_id) else {
            return Ok(None);
        };
        t.reader.read_doc(&t.layout, |i| cell(row, i)).map(Some)
    }
}

/// Reads the table, and its database when given, from `TRUNCATE [TABLE] [db.]name`.
fn truncate_target(sql: &str) -> Option<(Option<String>, String)> {
    /// Skips white space and comments.
    fn gap(mut s: &str) -> &str {
        loop {
            s = s.trim_start();
            if let Some(rest) = s.strip_prefix("/*") {
                s = rest.split_once("*/").map_or("", |(_, after)| after);
            } else if s.starts_with('#') || s.starts_with("-- ") {
                s = s.split_once('\n').map_or("", |(_, after)| after);
            } else {
                return s;
            }
        }
    }
    /// Reads one name, quoted or plain, and returns what follows it.
    fn name(s: &str) -> Option<(String, &str)> {
        let quote = s.chars().next().filter(|c| matches!(c, '`' | '"'));
        let Some(q) = quote else {
            let end = s
                .find(|c: char| {
                    c.is_ascii() && !(c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
                })
                .unwrap_or(s.len());
            return (end > 0).then(|| (s[..end].to_owned(), &s[end..]));
        };
        let mut out = String::new();
        let mut rest = &s[1..];
        loop {
            let at = rest.find(q)?;
            out.push_str(&rest[..at]);
            rest = &rest[at + 1..];
            // A doubled quote stands for the quote itself.
            let Some(more) = rest.strip_prefix(q) else {
                return (!out.is_empty()).then_some((out, rest));
            };
            out.push(q);
            rest = more;
        }
    }
    let after = gap(gap(sql).get(8..)?);
    // `TRUNCATE table` empties a table only when a name follows, so the word is never the name.
    let word = name(after).filter(|(w, _)| w.eq_ignore_ascii_case("TABLE"));
    let after = match word {
        Some((_, rest)) if !after.starts_with(['`', '"']) => gap(rest),
        _ => after,
    };
    let (first, rest) = name(after)?;
    let (db, table, rest) = match gap(rest).strip_prefix('.') {
        Some(rest) => {
            let (table, rest) = name(gap(rest))?;
            (Some(first), table, rest)
        }
        None => (None, first, rest),
    };
    // Anything else touching the name means it was not read whole.
    let whole = rest.is_empty() || rest.starts_with([';', '/', '#']) || gap(rest) != rest;
    whole.then_some((db, table))
}

/// Saves a checkpoint so that a stream resumes from it.
pub fn write_checkpoint_atomic(path: &Path, ckpt: &BinlogCheckpoint) -> io::Result<()> {
    let mut json = serde_json::to_vec_pretty(ckpt)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    json.push(b'\n');
    write_atomic_file(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binlog::{
        EVENT_DELETE_ROWS_V2, EVENT_FORMAT_DESC, EVENT_QUERY, EVENT_ROTATE, EVENT_TABLE_MAP,
        EVENT_UPDATE_ROWS_V2, EVENT_WRITE_ROWS_V2, EVENT_XID, MYSQL_TYPE_LONG, MYSQL_TYPE_TINY,
        MYSQL_TYPE_VARCHAR,
    };
    use talonsearch_core::parser::parse_query;
    use talonsearch_core::schema::IndexSchema;

    fn make_frame(
        event_type: u8,
        timestamp: u32,
        next_pos: u32,
        payload: &[u8],
        with_crc32: bool,
    ) -> Vec<u8> {
        let total = 19 + payload.len() + if with_crc32 { 4 } else { 0 };
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&timestamp.to_le_bytes());
        out.push(event_type);
        out.extend_from_slice(&1u32.to_le_bytes()); // server_id
        out.extend_from_slice(&(total as u32).to_le_bytes());
        out.extend_from_slice(&next_pos.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(payload);
        if with_crc32 {
            let crc = crc32fast::hash(&out);
            out.extend_from_slice(&crc.to_le_bytes());
        }
        out
    }

    fn fde_crc32_frame() -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&4u16.to_le_bytes());
        let mut sv = [0u8; 50];
        let label = b"11.4.2-MariaDB-log";
        sv[..label.len()].copy_from_slice(label);
        p.extend_from_slice(&sv);
        p.extend_from_slice(&1_700_000_000u32.to_le_bytes());
        p.push(19u8); // header_len
        p.extend_from_slice(&[0u8; 38]); // post-header lengths
        p.push(1u8); // CRC32 alg
        make_frame(EVENT_FORMAT_DESC, 1_700_000_000, 120, &p, true)
    }

    fn rotate_frame(file: &str, pos: u64, ts: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&pos.to_le_bytes());
        p.extend_from_slice(file.as_bytes());
        make_frame(EVENT_ROTATE, ts, if ts == 0 { 0 } else { 150 }, &p, ts != 0)
    }

    fn query_frame(schema: &str, sql: &str, next_pos: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&1u32.to_le_bytes()); // thread_id
        p.extend_from_slice(&0u32.to_le_bytes()); // exec_time
        p.push(schema.len() as u8);
        p.extend_from_slice(&0u16.to_le_bytes()); // err_code
        p.extend_from_slice(&0u16.to_le_bytes()); // status_vars_len
        p.extend_from_slice(schema.as_bytes());
        p.push(0);
        p.extend_from_slice(sql.as_bytes());
        make_frame(EVENT_QUERY, 1_700_000_001, next_pos, &p, true)
    }

    fn table_map_frame(
        table_id: u64,
        schema: &str,
        table: &str,
        col_names: &[&str],
        next_pos: u32,
    ) -> Vec<u8> {
        // Schema: (id LONG, title VARCHAR(200), body VARCHAR(200), tenant_id LONG, del TINY)
        let mut p = Vec::new();
        p.extend_from_slice(&table_id.to_le_bytes()[..6]);
        p.extend_from_slice(&1u16.to_le_bytes());
        p.push(schema.len() as u8);
        p.extend_from_slice(schema.as_bytes());
        p.push(0);
        p.push(table.len() as u8);
        p.extend_from_slice(table.as_bytes());
        p.push(0);
        p.push(5); // 5 cols
        p.extend_from_slice(&[
            MYSQL_TYPE_LONG,
            MYSQL_TYPE_VARCHAR,
            MYSQL_TYPE_VARCHAR,
            MYSQL_TYPE_LONG,
            MYSQL_TYPE_TINY,
        ]);
        // Metadata: 2 bytes LE for each VARCHAR (200 < 256 -> 1-byte len prefix)
        let mut meta = Vec::new();
        meta.extend_from_slice(&200u16.to_le_bytes());
        meta.extend_from_slice(&200u16.to_le_bytes());
        p.push(meta.len() as u8);
        p.extend_from_slice(&meta);
        p.push(0b0001_1111); // null bitmap (5 cols -> 1 byte)

        // Optional metadata: COLUMN_NAME (0x04)
        let mut name_buf = Vec::new();
        for &n in col_names {
            name_buf.push(n.len() as u8);
            name_buf.extend_from_slice(n.as_bytes());
        }
        p.push(0x04);
        p.push(name_buf.len() as u8);
        p.extend_from_slice(&name_buf);

        make_frame(EVENT_TABLE_MAP, 1_700_000_001, next_pos, &p, true)
    }

    fn encode_row(id: i32, title: &str, body: &str, tenant_id: i32, del: i8) -> Vec<u8> {
        let mut r = Vec::new();
        r.push(0u8); // null bitmap: none null
        r.extend_from_slice(&id.to_le_bytes());
        r.push(title.len() as u8);
        r.extend_from_slice(title.as_bytes());
        r.push(body.len() as u8);
        r.extend_from_slice(body.as_bytes());
        r.extend_from_slice(&tenant_id.to_le_bytes());
        r.push(del as u8);
        r
    }

    fn write_rows_frame(table_id: u64, rows: &[Vec<u8>], next_pos: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&table_id.to_le_bytes()[..6]);
        p.extend_from_slice(&1u16.to_le_bytes()); // flags
        p.extend_from_slice(&2u16.to_le_bytes()); // v2 extra_data_len = 2 (empty)
        p.push(5); // col_count
        p.push(0b0001_1111); // present bitmap
        for r in rows {
            p.extend_from_slice(r);
        }
        make_frame(EVENT_WRITE_ROWS_V2, 1_700_000_001, next_pos, &p, true)
    }

    fn update_rows_frame(table_id: u64, pairs: &[(Vec<u8>, Vec<u8>)], next_pos: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&table_id.to_le_bytes()[..6]);
        p.extend_from_slice(&1u16.to_le_bytes());
        p.extend_from_slice(&2u16.to_le_bytes());
        p.push(5);
        p.push(0b0001_1111);
        p.push(0b0001_1111);
        for (b, a) in pairs {
            p.extend_from_slice(b);
            p.extend_from_slice(a);
        }
        make_frame(EVENT_UPDATE_ROWS_V2, 1_700_000_002, next_pos, &p, true)
    }

    fn delete_rows_frame(table_id: u64, rows: &[Vec<u8>], next_pos: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&table_id.to_le_bytes()[..6]);
        p.extend_from_slice(&1u16.to_le_bytes());
        p.extend_from_slice(&2u16.to_le_bytes());
        p.push(5);
        p.push(0b0001_1111);
        for r in rows {
            p.extend_from_slice(r);
        }
        make_frame(EVENT_DELETE_ROWS_V2, 1_700_000_003, next_pos, &p, true)
    }

    fn xid_frame(xid: u64, next_pos: u32) -> Vec<u8> {
        make_frame(EVENT_XID, 1_700_000_003, next_pos, &xid.to_le_bytes(), true)
    }

    #[test]
    fn truncate_names_the_right_table() {
        let t =
            |sql: &str| truncate_target(sql).map(|(d, n)| format!("{}|{n}", d.unwrap_or_default()));
        for (sql, want) in [
            ("TRUNCATE audit", "|audit"),
            ("truncate table audit;", "|audit"),
            ("TRUNCATE TABLE `audit log`", "|audit log"),
            ("TRUNCATE `a``b` . `c.d`", "a`b|c.d"),
            ("TRUNCATE TABLE shop.audit WAIT 5", "shop|audit"),
            ("TRUNCATE /* nightly */ TABLE\n-- old\n audit", "|audit"),
            ("TRUNCATE `table`", "|table"),
        ] {
            assert_eq!(t(sql).as_deref(), Some(want), "{sql}");
        }
        assert_eq!(
            t("TRUNCATE TABLE products\u{2013}archive").as_deref(),
            Some("|products\u{2013}archive")
        );
        assert_eq!(t("TRUNCATE TABLE products-archive"), None);
        assert_eq!(t("TRUNCATE TABLE `open"), None);
        assert_eq!(t("TRUNCATE"), None);
    }

    #[test]
    fn binlog_v4_multi_table_soft_delete_and_live_shm_sync() {
        let root = std::env::temp_dir().join(format!("talon_mysql_cdc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let laws_dir = root.join("laws");
        let guides_dir = root.join("guides");
        let ckpt = root.join("binlog.checkpoint");

        let laws_eng =
            Arc::new(TalonEngine::create_empty(&laws_dir, IndexSchema::default()).unwrap());
        let guides_eng =
            Arc::new(TalonEngine::create_empty(&guides_dir, IndexSchema::default()).unwrap());
        let laws_reader = TalonEngine::open_read_only_live(&laws_dir).unwrap();
        let guides_reader = TalonEngine::open_read_only_live(&guides_dir).unwrap();

        let make_map = |table: &str, dir: &str| TableMapping {
            schema: "app".into(),
            table: table.into(),
            id_col: Some("id".into()),
            title_col: Some("title".into()),
            code_col: None,
            body_col: Some("body".into()),
            tenant_id_col: Some("tenant_id".into()),
            category_col: None,
            status_col: None,
            year_col: None,
            columns: None,
            index_dir: Some(dir.into()),
            index_schema: None,
            backfill_where: Some("del = 0".into()),
            soft_delete_col: Some("del".into()),
            soft_delete_value: Some("1".into()),
        };

        let mut proc = MysqlCdcProcessor::new_multi(
            vec![
                (make_map("laws", "laws"), Arc::clone(&laws_eng)),
                (make_map("guides", "guides"), Arc::clone(&guides_eng)),
            ],
            Some(ckpt.clone()),
        )
        .unwrap();

        let cols = ["id", "title", "body", "tenant_id", "del"];
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();

        // Tx 1: Insert id=1 into both laws and guides (no collision!), plus soft-deleted id=2 skipped.
        proc.apply_raw_event(&query_frame("app", "BEGIN", 200)).unwrap();
        proc.apply_raw_event(&table_map_frame(101, "app", "laws", &cols, 260)).unwrap();
        proc.apply_raw_event(&write_rows_frame(
            101,
            &[
                encode_row(1, "Overtime Pay Law", "Overtime applies after 40 hours", 7, 0),
                encode_row(2, "Deleted Draft Law", "Should never be indexed", 7, 1),
            ],
            360,
        ))
        .unwrap();
        proc.apply_raw_event(&table_map_frame(102, "app", "guides", &cols, 420)).unwrap();
        proc.apply_raw_event(&write_rows_frame(
            102,
            &[encode_row(1, "Onboarding Guide", "New hire checklist", 7, 0)],
            500,
        ))
        .unwrap();
        // Before XID commit, live readers must not see uncommitted rows.
        assert!(laws_reader.search(&parse_query("overtime", 5)).hits.is_empty());
        proc.apply_raw_event(&xid_frame(42, 531)).unwrap();

        // After XID commit, both live readers see isolated id=1 docs and checkpoint is persisted!
        assert_eq!(laws_reader.search(&parse_query("overtime", 5)).hits.len(), 1);
        assert!(laws_reader.get_doc(2).is_none());
        assert_eq!(guides_reader.search(&parse_query("onboarding", 5)).hits.len(), 1);
        assert_eq!(proc.checkpoint().file, "mysql-bin.000001");
        assert_eq!(proc.checkpoint().pos, 531);

        // Tx 2: Soft-delete laws id=1 via UPDATE (del: 0 -> 1) and hard-delete guides id=1.
        proc.apply_raw_event(&query_frame("app", "BEGIN", 600)).unwrap();
        proc.apply_raw_event(&update_rows_frame(
            101,
            &[(
                encode_row(1, "Overtime Pay Law", "Overtime applies after 40 hours", 7, 0),
                encode_row(1, "Overtime Pay Law", "Overtime applies after 40 hours", 7, 1),
            )],
            720,
        ))
        .unwrap();
        proc.apply_raw_event(&delete_rows_frame(
            102,
            &[encode_row(1, "Onboarding Guide", "New hire checklist", 7, 0)],
            800,
        ))
        .unwrap();
        proc.apply_raw_event(&xid_frame(43, 831)).unwrap();

        assert!(laws_reader.search(&parse_query("overtime", 5)).hits.is_empty());
        assert!(guides_reader.search(&parse_query("onboarding", 5)).hits.is_empty());
        assert_eq!(proc.stats.inserts, 2);
        assert_eq!(proc.stats.deletes, 2);
        assert_eq!(proc.stats.commits, 2);

        // Reload checkpoint from disk to verify atomic persistence.
        let reloaded = MysqlCdcProcessor::new_multi(
            vec![(make_map("laws", "laws"), Arc::clone(&laws_eng))],
            Some(ckpt),
        )
        .unwrap();
        assert_eq!(reloaded.checkpoint().file, "mysql-bin.000001");
        assert_eq!(reloaded.checkpoint().pos, 831);

        // MariaDB GTID event with FL_STANDALONE=0 must open a transaction without QUERY("BEGIN"),
        // buffer writes until XID, and reject compressed/partial binlog events & reused table_ids.
        let mut gtid_payload = Vec::new();
        gtid_payload.extend_from_slice(&7u64.to_le_bytes()); // seq_no
        gtid_payload.extend_from_slice(&0u32.to_le_bytes()); // domain_id
        gtid_payload.push(0x00); // flags: FL_STANDALONE clear -> opens tx!
        let gtid_frame =
            make_frame(crate::binlog::EVENT_MARIADB_GTID, 1_700_000_002, 860, &gtid_payload, true);
        proc.apply_raw_event(&gtid_frame).unwrap();
        assert!(!proc.is_idle(), "MARIADB_GTID_EVENT with FL_STANDALONE=0 must open tx");
        proc.apply_raw_event(&write_rows_frame(
            101,
            &[encode_row(50, "MariaDB GTID Tx Doc", "Buffered until XID", 7, 0)],
            920,
        ))
        .unwrap();
        assert!(laws_reader.get_doc(50).is_none(), "uncommitted GTID tx row must stay buffered");
        proc.apply_raw_event(&xid_frame(44, 951)).unwrap();
        assert!(laws_reader.get_doc(50).is_some(), "XID must commit GTID tx row");
        assert_eq!(proc.checkpoint().pos, 951);

        // Table-ID reuse by an unmapped table must clear stale resolved mapping and skip rows.
        proc.apply_raw_event(&table_map_frame(101, "app", "unmapped_audit", &cols, 990)).unwrap();
        proc.apply_raw_event(&write_rows_frame(
            101,
            &[encode_row(999, "Unmapped Row", "Must never enter laws", 7, 0)],
            1040,
        ))
        .unwrap();
        assert!(laws_reader.get_doc(999).is_none());

        // Multi-byte UTF-8 QUERY must not panic on prefix checks.
        proc.apply_raw_event(&query_frame("app", "日本語のコメント付きクエリ", 1080)).unwrap();

        // Fail closed on compressed / partial binlog events.
        for bad_type in [
            crate::binlog::EVENT_PARTIAL_UPDATE_ROWS_V2,
            crate::binlog::EVENT_TRANSACTION_PAYLOAD,
            crate::binlog::EVENT_MARIADB_WRITE_ROWS_COMPRESSED_V2,
        ] {
            let bad_frame = make_frame(bad_type, 1_700_000_003, 1100, &[0u8; 8], true);
            let err = proc.apply_raw_event(&bad_frame).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }

        // Artificial ROTATE_EVENT with trailing CRC32 (MariaDB 10.2+ / MySQL 8+ on FLUSH LOGS)
        // must strip the 4-byte checksum cleanly instead of appending binary garbage to filename.
        let mut rot_payload = Vec::new();
        rot_payload.extend_from_slice(&4u64.to_le_bytes());
        rot_payload.extend_from_slice(b"mariadb-bin.000002");
        let artificial_crc_rot = make_frame(EVENT_ROTATE, 0, 0, &rot_payload, true);
        let (_, ev) = proc.decoder.decode_event(&artificial_crc_rot).unwrap();
        match ev {
            BinlogEvent::Rotate { next_position, next_file } => {
                assert_eq!(next_position, 4);
                assert_eq!(next_file, "mariadb-bin.000002");
            }
            other => panic!("expected Rotate, got {other:?}"),
        }

        drop((reloaded, proc, laws_reader, guides_reader, laws_eng, guides_eng));
        let _ = fs::remove_dir_all(&root);
    }
}
