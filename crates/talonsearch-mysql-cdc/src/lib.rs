pub mod binlog;
mod ddl;
mod values;
pub mod wire;

use crate::binlog::{BinlogDecoder, BinlogEvent, EventHeader, RowValue, TableMapInfo};
use crate::ddl::Ddl;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use talonsearch_cdc_common::followed::{FollowedColumn, FollowedQuery, ReadRows};
use talonsearch_cdc_common::ops::{DocOp, Targets, SAVE_EVERY};
pub use talonsearch_cdc_common::TableMapping;
use talonsearch_cdc_common::{write_atomic_file, TableEngines};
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
    /// When the server had this file already, in seconds by its clock, or 0. See `BINLOG_BEGAN_AGAIN`.
    #[serde(default)]
    pub time: u32,
}

/// A mapped table: where its rows go and how to read them.
#[derive(Debug, Clone)]
struct ResolvedTable {
    engine_idx: usize,
    reader: Arc<RowReader>,
    layout: RowLayout,
}

/// The error when a file of the binlog is newer than the position in it, as after `RESET MASTER`. The names of
/// the files begin again then, so the position would be one of other changes.
pub const BINLOG_BEGAN_AGAIN: &str = "the binlog began again";

/// How the error starts when a change does not fit the columns that the server had at the start.
pub const SCHEMA_DRIFT: &str = "schema drift detected on";
/// How the error starts when a table got rows, or lost some, that the binlog does not have.
pub const READ_AGAIN: &str = "a table must be read again:";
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

/// Whether a value from the binlog, which has the bytes of the column's character set, may be another text
/// than it seems. Queries return UTF-8. `charset` is empty for a column that is no text.
fn is_unsure(value: &str, charset: &str) -> bool {
    match charset {
        "" | "ascii" => value.contains('\u{fffd}'),
        "ucs2" | "utf16" | "utf16le" | "utf32" => true,
        _ if charset.starts_with("utf8") => value.contains('\u{fffd}'),
        _ => !value.is_ascii(),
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
    pub rotates: u64,
}

/// Stateful MySQL/MariaDB Binlog v4 consumer routing committed row events into one or more
/// `TalonEngine` instances, with per-transaction batching, soft-delete handling, and atomic
/// WAL-synced binlog checkpoint persistence.
pub struct MysqlCdcProcessor {
    pub(crate) targets: Targets,
    /// External column lists (`schema.table` -> ordered column names) populated from `INFORMATION_SCHEMA`.
    table_columns: FxHashMap<String, Vec<String>>,
    /// The `COLUMN_TYPE` of each of those columns, when the server gave it, and its `binlog_types`.
    table_types: FxHashMap<String, Vec<(String, &'static [u8])>>,
    /// The character set of each text column of a table, by its name in small letters.
    charsets: FxHashMap<String, FxHashMap<String, String>>,
    /// Prepared XA transactions that change no followed table.
    prepared: FxHashSet<String>,
    /// Tables that were dropped since their columns were read.
    gone: FxHashSet<String>,
    resolved: FxHashMap<u64, ResolvedTable>,
    /// The columns of a table that queries follow.
    /// Each column with its character set.
    followed: FxHashMap<u64, Vec<(FollowedColumn, String)>>,
    /// The position to save once the queries have read what changed before it.
    after_reading: Option<BinlogCheckpoint>,
    pub decoder: BinlogDecoder,
    checkpoint_path: Option<PathBuf>,
    checkpoint: BinlogCheckpoint,
    is_saved: bool,
    last_save: Option<Instant>,
    current_file: String,
    /// When the server made it, once this session was told.
    file_time: Option<u32>,
    current_gtid: Option<String>,
    pub stats: CdcStats,
}

impl std::fmt::Debug for MysqlCdcProcessor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MysqlCdcProcessor")
            .field("tables", &self.targets.mappings().len())
            .field("idle", &self.targets.is_idle())
            .field("checkpoint", &self.checkpoint)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl MysqlCdcProcessor {
    /// Creates a processor where each table goes to its own index, or to one that it shares with
    /// others.
    pub fn new_multi(entries: TableEngines, checkpoint_path: Option<PathBuf>) -> io::Result<Self> {
        let targets = Targets::new(entries, "1")?;
        let mut table_columns = FxHashMap::default();
        for m in targets.mappings() {
            if let Some(cols) = &m.columns {
                table_columns.insert(format!("{}.{}", m.schema, m.table), cols.clone());
            }
        }
        let saved = checkpoint_path.as_deref().map(read_checkpoint).transpose()?.flatten();
        let checkpoint = saved.unwrap_or_default();
        let current_file = checkpoint.file.clone();
        let current_gtid = checkpoint.gtid.clone();
        let mut decoder = BinlogDecoder::new();
        decoder.set_tracked_tables(tracked_tables(&targets));
        Ok(Self {
            targets,
            table_columns,
            table_types: FxHashMap::default(),
            charsets: FxHashMap::default(),
            prepared: FxHashSet::default(),
            gone: FxHashSet::default(),
            resolved: FxHashMap::default(),
            followed: FxHashMap::default(),
            after_reading: None,
            decoder,
            checkpoint_path,
            checkpoint,
            is_saved: true,
            last_save: None,
            current_file,
            file_time: None,
            current_gtid,
            stats: CdcStats::default(),
        })
    }

    /// Keeps an index equal to a query over the tables that it names.
    pub fn follow_query(&mut self, query: FollowedQuery) {
        self.targets.follow_query(query);
        self.decoder.set_tracked_tables(tracked_tables(&self.targets));
    }

    /// The position after the last change that the queries must read.
    pub(crate) const fn after_reading(&self) -> Option<&BinlogCheckpoint> {
        self.after_reading.as_ref()
    }

    /// Reads what has changed for the queries, and then saves the position that had to wait for it.
    pub(crate) fn read_followed(&mut self, db: &mut dyn ReadRows) -> io::Result<()> {
        self.targets.read_followed(db)?;
        if self.targets.is_unread() {
            return Ok(());
        }
        self.after_reading.take().map_or(Ok(()), |at| self.arrived(at))
    }

    fn note_rows<'a>(&mut self, table_id: u64, rows: impl Iterator<Item = &'a Vec<RowValue>>) {
        let Some(columns) = self.followed.get(&table_id) else { return };
        for row in rows {
            for (column, charset) in columns {
                let value = column.at.and_then(|at| cell(row, at));
                if value.is_some_and(|v| is_unsure(&v, charset)) {
                    self.targets.note_all(column.query);
                } else {
                    self.targets.note_row(&[*column], |i| cell(row, i));
                }
            }
        }
    }

    pub fn checkpoint(&self) -> &BinlogCheckpoint {
        &self.checkpoint
    }

    /// Where a first copy that has not ended yet began.
    fn copy_file(&self) -> Option<PathBuf> {
        let mut name = self.checkpoint_path.as_ref()?.as_os_str().to_owned();
        name.push(".copy");
        Some(PathBuf::from(name))
    }

    /// Starts a first copy at `now` and returns the position to follow the changes from. When an earlier
    /// copy was not finished, that is where it began: rows that it wrote may be deleted since.
    pub(crate) fn copy_from(&self, now: BinlogCheckpoint) -> io::Result<BinlogCheckpoint> {
        let Some(file) = self.copy_file() else {
            return Ok(now);
        };
        let has_rows = |e: &Arc<TalonEngine>| e.meta().doc_count > 0 || e.l0_len() > 0;
        if self.targets.engines().iter().any(has_rows) {
            if let Some(began) = read_checkpoint(&file)? {
                return Ok(began);
            }
        }
        write_checkpoint_atomic(&file, &now)?;
        Ok(now)
    }

    /// Call once the position of the copy is saved.
    pub(crate) fn end_copy(&self) -> io::Result<()> {
        self.copy_file().map_or(Ok(()), fs::remove_file)
    }

    /// Column names of a table, once read from the server or given in its mapping.
    pub(crate) fn columns_of(&self, schema: &str, table: &str) -> Option<&[String]> {
        self.table_columns.get(&format!("{schema}.{table}")).map(Vec::as_slice)
    }

    /// Registers ordered column names and types (`COLUMN_TYPE`), unsigned flags, and optional ENUM labels for `schema.table`.
    pub fn set_table_metadata(
        &mut self,
        schema: &str,
        table: &str,
        columns: Vec<String>,
        column_types: Vec<String>,
        unsigned_flags: Vec<bool>,
        labels: Vec<Option<Vec<String>>>,
    ) {
        self.gone.remove(&format!("{schema}.{table}"));
        self.table_columns.insert(format!("{schema}.{table}"), columns);
        let types = column_types.into_iter().map(|t| {
            let types = binlog_types(&t);
            (t, types)
        });
        self.table_types.insert(format!("{schema}.{table}"), types.collect());
        self.decoder.set_table_unsigned(schema, table, unsigned_flags);
        self.decoder.set_table_labels(schema, table, labels);
    }

    pub(crate) fn set_charsets(&mut self, key: &str, charsets: Vec<(String, String)>) {
        self.charsets.insert(key.to_owned(), charsets.into_iter().collect());
    }

    /// Goes on from this position, and saves it.
    pub fn record_checkpoint(&mut self, ckpt: BinlogCheckpoint) -> io::Result<()> {
        if ckpt.file.is_empty() || ckpt.pos == 0 {
            return Ok(());
        }
        self.note_checkpoint(ckpt);
        self.save_checkpoint()
    }

    fn note_checkpoint(&mut self, ckpt: BinlogCheckpoint) {
        self.current_file.clone_from(&ckpt.file);
        self.current_gtid.clone_from(&ckpt.gtid);
        self.checkpoint = ckpt;
        self.is_saved = false;
    }

    pub const fn is_saved(&self) -> bool {
        self.is_saved
    }

    /// Fsyncs every dirty engine's WAL before atomically persisting the binlog checkpoint. Changes after
    /// the saved one are applied again after a stop, which changes nothing.
    pub fn save_checkpoint(&mut self) -> io::Result<()> {
        if self.is_saved || self.checkpoint.file.is_empty() {
            return Ok(());
        }
        self.targets.sync()?;
        if let Some(ref p) = self.checkpoint_path {
            write_checkpoint_atomic(p, &self.checkpoint)?;
        }
        self.is_saved = true;
        self.last_save = Some(Instant::now());
        Ok(())
    }

    /// Decodes and applies one raw Binlog v4 event frame (starting at the 19-byte event header).
    pub(crate) fn begin_session(&mut self) {
        self.file_time = None;
    }

    /// Whether the server has told in this session of which file its events are, and it is the expected one.
    pub(crate) fn knows_file(&self) -> bool {
        self.file_time.is_some()
    }

    pub fn apply_raw_event(&mut self, frame: &[u8]) -> io::Result<()> {
        let (header, ev) = self
            .decoder
            .decode_event(frame)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        self.apply_event(&header, ev)
    }

    pub fn apply_event(&mut self, header: &EventHeader, ev: BinlogEvent) -> io::Result<()> {
        match ev {
            BinlogEvent::Ignored { .. } => {}
            // The server sends this first, whatever the position, with the time when it made the file.
            BinlogEvent::FormatDescription { .. } => {
                let at = &self.checkpoint;
                if at.time != 0 && at.file == self.current_file && header.timestamp > at.time {
                    return Err(io::Error::new(io::ErrorKind::NotFound, BINLOG_BEGAN_AGAIN));
                }
                self.file_time = Some(header.timestamp);
            }
            BinlogEvent::Rotate { next_position, next_file } => {
                if !next_file.is_empty() {
                    self.current_file.clone_from(&next_file);
                    self.stats.rotates += 1;
                    // Real rotation (non-zero timestamp) outside an active transaction advances checkpoint.
                    if header.timestamp != 0 && self.targets.is_idle() && next_position > 0 {
                        let ckpt = BinlogCheckpoint {
                            file: next_file,
                            pos: next_position,
                            gtid: self.current_gtid.clone(),
                            // Its own beginning tells.
                            time: 0,
                        };
                        if self.targets.is_unread() {
                            self.after_reading = Some(ckpt);
                        } else {
                            self.record_checkpoint(ckpt)?;
                        }
                    }
                }
            }
            BinlogEvent::Gtid { gtid, starts_tx } => {
                self.current_gtid = Some(gtid);
                if starts_tx {
                    self.targets.begin();
                }
            }
            BinlogEvent::Query { schema, query } => {
                let trimmed = query.trim();
                if trimmed.eq_ignore_ascii_case("BEGIN") {
                    self.targets.begin();
                } else if trimmed.eq_ignore_ascii_case("COMMIT") {
                    self.commit_tx(header.next_position)?;
                } else if trimmed.eq_ignore_ascii_case("ROLLBACK") {
                    self.targets.roll_back();
                } else if let Some(xa) = ddl::read_xa(trimmed) {
                    self.apply_xa(xa);
                } else if let Some(table) = ddl::truncate_target(trimmed) {
                    self.stats.truncates += 1;
                    self.apply_truncate(&table?.key(&schema))?;
                } else {
                    self.apply_ddl(&schema, &ddl::read(trimmed))?;
                }
            }
            BinlogEvent::Xid { .. } | BinlogEvent::XaPrepare { one_phase: true, .. } => {
                self.commit_tx(header.next_position)?;
            }
            BinlogEvent::XaPrepare { xid, .. } => {
                if self.targets.has_pending() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "the XA transaction {xid} changes a followed table, which is not supported, because its rows are sent before it is committed. Change these tables in ordinary transactions, or set `every` on the source. To go on once `XA RECOVER` lists none: with `talonsearch serve`, delete the .mysql-*.checkpoint files in `data_dir`; {AFTER_DRIFT}"
                        ),
                    ));
                }
                self.targets.roll_back();
                self.prepared.insert(xid);
            }
            BinlogEvent::TableMap(tm) => {
                self.resolve_table_map(&tm)?;
            }
            BinlogEvent::WriteRows { table_id, rows } => {
                self.note_rows(table_id, rows.iter());
                for row in &rows {
                    if let Some((engine_idx, is_del)) = self.check_soft_delete(table_id, row) {
                        if !is_del {
                            if let Some(doc) = self.row_to_doc(table_id, row)? {
                                self.targets.write(engine_idx, DocOp::Upsert(doc))?;
                                self.stats.inserts += 1;
                            }
                        }
                    }
                }
                self.reached(header.next_position)?;
            }
            BinlogEvent::UpdateRows { table_id, rows } => {
                self.note_rows(table_id, rows.iter().flat_map(|(before, after)| [before, after]));
                for (before, after) in &rows {
                    let old_id = self.extract_engine_and_id(table_id, before)?.map(|(_, id)| id);
                    let new_pair = self.extract_engine_and_id(table_id, after)?;
                    if let Some((engine_idx, new_id)) = new_pair {
                        let pk_changed = old_id.as_ref().is_some_and(|oid| *oid != new_id);
                        let is_del =
                            self.check_soft_delete(table_id, after).is_some_and(|(_, d)| d);
                        if is_del {
                            if pk_changed {
                                self.targets.write(engine_idx, DocOp::Delete(old_id.unwrap()))?;
                            }
                            self.targets.write(engine_idx, DocOp::Delete(new_id))?;
                            self.stats.deletes += 1;
                        } else {
                            if pk_changed {
                                self.targets.write(engine_idx, DocOp::Delete(old_id.unwrap()))?;
                            }
                            if let Some(doc) = self.row_to_doc(table_id, after)? {
                                self.targets.write(engine_idx, DocOp::Upsert(doc))?;
                                self.stats.updates += 1;
                            }
                        }
                    }
                }
                self.reached(header.next_position)?;
            }
            BinlogEvent::DeleteRows { table_id, rows } => {
                self.note_rows(table_id, rows.iter());
                for row in &rows {
                    if let Some((engine_idx, id)) = self.extract_engine_and_id(table_id, row)? {
                        self.targets.write(engine_idx, DocOp::Delete(id))?;
                        self.stats.deletes += 1;
                    }
                }
                self.reached(header.next_position)?;
            }
            BinlogEvent::Heartbeat => {
                self.reached(header.next_position)?;
            }
        }
        Ok(())
    }

    fn apply_xa(&mut self, xa: ddl::Xa) {
        match xa {
            ddl::Xa::Start => self.targets.begin(),
            ddl::Xa::End { xid, is_commit } => {
                self.targets.roll_back();
                if !self.prepared.remove(&xid) && is_commit {
                    talonsearch_core::log!(
                        "talonsearch-mysql-cdc: WARNING — the XA transaction {xid} was prepared before its changes were followed; if it changed a followed table, read that again"
                    );
                }
            }
        }
    }

    /// The binlog has no rows for what these statements do to a table.
    fn apply_ddl(&mut self, schema: &str, ddl: &Ddl) -> io::Result<()> {
        let is_followed = |key: &String| self.targets.is_followed(key);
        // Before anything is emptied, so that searches keep the old rows until the new ones are read.
        if let Some(key) = ddl.replaced.iter().map(|n| n.key(schema)).find(is_followed) {
            return Err(read_again(&format!("{key} was replaced")));
        }
        let mut gone: Vec<String> =
            ddl.gone.iter().map(|n| n.key(schema)).filter(is_followed).collect();
        if let Some(db) = &ddl.dropped_database {
            let of_db = self.targets.mappings().iter().filter(|m| m.schema == *db);
            gone.extend(of_db.map(|m| format!("{}.{}", m.schema, m.table)));
        }
        for key in gone {
            if self.targets.note_all_of(&key) {
                return Err(read_again(&format!("{key} was dropped, and a query needs it")));
            }
            let Some((_, engine_idx)) = self.targets.table(&key) else { continue };
            if !self.targets.clear(engine_idx)? {
                return Err(read_again(&format!("{key} was dropped, and shares its index")));
            }
            self.gone.insert(key);
        }
        Ok(())
    }

    fn apply_truncate(&mut self, key: &str) -> io::Result<()> {
        self.targets.note_all_of(key);
        let Some((_, engine_idx)) = self.targets.table(key) else {
            return Ok(());
        };
        if !self.targets.clear(engine_idx)? {
            talonsearch_core::log!(
                "talonsearch-mysql-cdc: TRUNCATE on {key} is not mirrored, because its index also holds other tables; rebuild the index"
            );
        }
        Ok(())
    }

    fn commit_tx(&mut self, next_position: u32) -> io::Result<()> {
        self.targets.commit()?;
        self.stats.commits += 1;
        self.reached(next_position)
    }

    /// Notes a position in the current file, unless a transaction is open, and saves it now and then.
    fn reached(&mut self, next_position: u32) -> io::Result<()> {
        if !self.targets.is_idle() || next_position == 0 || self.current_file.is_empty() {
            return Ok(());
        }
        let at = BinlogCheckpoint {
            file: self.current_file.clone(),
            pos: u64::from(next_position),
            gtid: self.current_gtid.clone(),
            time: self.file_time.unwrap_or(0),
        };
        if self.targets.is_unread() {
            self.after_reading = Some(at);
            return Ok(());
        }
        self.arrived(at)
    }

    fn arrived(&mut self, at: BinlogCheckpoint) -> io::Result<()> {
        self.note_checkpoint(at);
        if self.last_save.is_some_and(|at| at.elapsed() < SAVE_EVERY) {
            return Ok(());
        }
        self.save_checkpoint()
    }

    fn resolve_table_map(&mut self, tm: &TableMapInfo) -> io::Result<()> {
        // Always drop any stale resolution for a reused table_id before checking mappings.
        self.resolved.remove(&tm.table_id);
        self.followed.remove(&tm.table_id);
        let key = format!("{}.{}", tm.schema, tm.table);
        if !self.targets.is_followed(&key) {
            return Ok(());
        }
        let cols_slice: &[String] = if let Some(ref names) = tm.column_names {
            names.as_slice()
        } else if self.gone.contains(&key) {
            return Err(read_again(&format!("{key} was dropped and made again")));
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
        let followed = self.targets.followed_columns(&key, cols_slice, true);
        if !followed.is_empty() {
            let charsets = self.charsets.get(&key);
            let with_charset = |c: FollowedColumn| {
                let name = c.at.map(|at| cols_slice[at].to_lowercase());
                let charset = name.and_then(|name| charsets?.get(&name).cloned());
                (c, charset.unwrap_or_default())
            };
            self.followed.insert(tm.table_id, followed.into_iter().map(with_charset).collect());
        }
        let Some((reader, engine_idx)) = self.targets.table(&key) else {
            return Ok(());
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

/// `schema.table` of each table whose rows are needed.
fn tracked_tables(targets: &Targets) -> FxHashSet<String> {
    targets.mappings().iter().map(|m| format!("{}.{}", m.schema, m.table)).collect()
}

fn read_again(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{READ_AGAIN} {why} ({AFTER_DRIFT})"))
}

pub fn read_checkpoint(path: &Path) -> io::Result<Option<BinlogCheckpoint>> {
    let raw = match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        raw => raw?,
    };
    serde_json::from_slice(&raw).map(Some).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("corrupt binlog checkpoint in {}: {e}", path.display()),
        )
    })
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
        assert!(laws_reader.search(&parse_query("overtime", 5)).unwrap().hits.is_empty());
        proc.apply_raw_event(&xid_frame(42, 531)).unwrap();

        // After XID commit, both live readers see isolated id=1 docs and checkpoint is persisted!
        assert_eq!(laws_reader.search(&parse_query("overtime", 5)).unwrap().hits.len(), 1);
        assert!(laws_reader.get_doc(2).unwrap().is_none());
        assert_eq!(guides_reader.search(&parse_query("onboarding", 5)).unwrap().hits.len(), 1);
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

        assert!(laws_reader.search(&parse_query("overtime", 5)).unwrap().hits.is_empty());
        assert!(guides_reader.search(&parse_query("onboarding", 5)).unwrap().hits.is_empty());
        assert_eq!(proc.stats.inserts, 2);
        assert_eq!(proc.stats.deletes, 2);
        assert_eq!(proc.stats.commits, 2);

        // Reload checkpoint from disk to verify atomic persistence.
        proc.save_checkpoint().unwrap();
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
        assert!(!proc.targets.is_idle(), "MARIADB_GTID_EVENT with FL_STANDALONE=0 must open tx");
        proc.apply_raw_event(&write_rows_frame(
            101,
            &[encode_row(50, "MariaDB GTID Tx Doc", "Buffered until XID", 7, 0)],
            920,
        ))
        .unwrap();
        assert!(
            laws_reader.get_doc(50).unwrap().is_none(),
            "uncommitted GTID tx row must stay buffered"
        );
        proc.apply_raw_event(&xid_frame(44, 951)).unwrap();
        assert!(laws_reader.get_doc(50).unwrap().is_some(), "XID must commit GTID tx row");
        assert_eq!(proc.checkpoint().pos, 951);

        // Table-ID reuse by an unmapped table must clear stale resolved mapping and skip rows.
        proc.apply_raw_event(&table_map_frame(101, "app", "unmapped_audit", &cols, 990)).unwrap();
        proc.apply_raw_event(&write_rows_frame(
            101,
            &[encode_row(999, "Unmapped Row", "Must never enter laws", 7, 0)],
            1040,
        ))
        .unwrap();
        assert!(laws_reader.get_doc(999).unwrap().is_none());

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
    #[test]
    fn a_copy_that_is_started_again_goes_on_from_where_it_began() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_copy_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine =
            Arc::new(TalonEngine::create_empty(&dir.join("i"), IndexSchema::default()).unwrap());
        let map =
            TableMapping { schema: "app".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc = MysqlCdcProcessor::new_multi(
            vec![(map, Arc::clone(&engine))],
            Some(dir.join("binlog.checkpoint")),
        )
        .unwrap();
        let at = |pos| BinlogCheckpoint { file: "bin.1".into(), pos, ..Default::default() };
        assert_eq!(proc.copy_from(at(10)).unwrap(), at(10));
        // Nothing was copied, so nothing can be out of date.
        assert_eq!(proc.copy_from(at(20)).unwrap(), at(20));
        engine.upsert_live(DocInput { id: 1, ..DocInput::default() }).unwrap();
        assert_eq!(proc.copy_from(at(30)).unwrap(), at(20));
        proc.end_copy().unwrap();
        assert_eq!(proc.copy_from(at(40)).unwrap(), at(40));

        // A comment in front hides no TRUNCATE.
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        proc.apply_raw_event(&query_frame("app", "/* x */ -- y\n truncate t", 50)).unwrap();
        assert!(engine.get_doc(1).unwrap().is_none());
        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    /// MySQL writes `XA START` as a statement, and `one_phase` for a transaction that is complete.
    #[test]
    fn rows_of_an_xa_transaction_wait_for_its_commit() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_xa_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let map = TableMapping {
            schema: "app".into(),
            table: "t".into(),
            id_col: Some("id".into()),
            title_col: Some("title".into()),
            ..TableMapping::default()
        };
        let entries = vec![(map, Arc::clone(&engine))];
        let mut proc = MysqlCdcProcessor::new_multi(entries, None).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        let mut xa = |id: i32, one_phase: u8| {
            let cols = ["id", "title", "body", "tenant_id", "del"];
            proc.apply_raw_event(&query_frame("app", "XA START X'61',X'',1", 10))?;
            proc.apply_raw_event(&table_map_frame(7, "app", "t", &cols, 20))?;
            proc.apply_raw_event(&write_rows_frame(7, &[encode_row(id, "x", "", 0, 0)], 30))?;
            proc.apply_raw_event(&query_frame("app", "XA END X'61',X'',1", 40))?;
            assert!(engine.get_doc(id as u64).unwrap().is_none());
            let event = [one_phase, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, b'a'];
            proc.apply_raw_event(&make_frame(38, 1_700_000_001, 50, &event, true))
        };
        xa(1, 1).unwrap();
        let refused = xa(2, 0).unwrap_err().to_string();
        assert!(
            refused.contains("XA transaction X'61',X'',1 changes a followed table"),
            "{refused}"
        );
        assert!(engine.get_doc(1).unwrap().is_some() && engine.get_doc(2).unwrap().is_none());
        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn commits_that_come_fast_do_not_each_wait_for_the_disk() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_save_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let file = dir.join("binlog.checkpoint");
        let mut proc = MysqlCdcProcessor::new_multi(Vec::new(), Some(file.clone())).unwrap();
        proc.apply_raw_event(&rotate_frame("bin.1", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        let saved = || read_checkpoint(&file).unwrap().unwrap().pos;
        let (began, mut saves, mut last) = (Instant::now(), 0, 0);
        for pos in 1..=2_000u32 {
            proc.apply_raw_event(&xid_frame(1, 100 + pos)).unwrap();
            assert_eq!(proc.checkpoint().pos, u64::from(100 + pos));
            if saved() != last {
                (saves, last) = (saves + 1, saved());
            }
        }
        assert!(saves <= 1 + began.elapsed().as_millis() / SAVE_EVERY.as_millis(), "{saves}");
        std::thread::sleep(SAVE_EVERY);
        proc.apply_raw_event(&xid_frame(1, 9_000)).unwrap();
        assert_eq!(saved(), 9_000);
        proc.apply_raw_event(&xid_frame(1, 9_100)).unwrap();
        proc.save_checkpoint().unwrap();
        assert_eq!(saved(), 9_100);
        fs::remove_dir_all(&dir).unwrap();
    }
}
