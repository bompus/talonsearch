#![forbid(unsafe_code)]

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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use talonsearch_cdc_common::followed::{FollowedColumn, FollowedQuery, ReadRows};
use talonsearch_cdc_common::ops::{DocOp, Targets, SAVE_EVERY};
pub use talonsearch_cdc_common::TableMapping;
use talonsearch_cdc_common::{write_atomic_file, TableEngines};
use talonsearch_cdc_common::{Column, ColumnKind, RowLayout, RowReader};
use talonsearch_core::doc::DocInput;
use talonsearch_core::mapping::DocRef;
use talonsearch_core::{now_unix_ms, WriterHealthState};

/// How often to refresh `heartbeat_ms` during idle or long-transaction periods without advancing `last_sync_ms`.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// Interval requested from MySQL/MariaDB for server binlog heartbeats (`@source_heartbeat_period` / `@master_heartbeat_period`).
const SERVER_HEARTBEAT_EVERY: Duration = Duration::from_secs(5);
/// Maximum silence from the MySQL/MariaDB binlog stream before declaring the peer dead (`TimedOut`) and reconnecting.
const PEER_LIVENESS_TIMEOUT: Duration = Duration::from_secs(15);

/// Encodes a MySQL/MariaDB binlog position into a monotonic `u64` cursor for `state.shm`:
/// `(file_seq << 32) | pos` when `file` ends in `.<digits>` and `pos <= u32::MAX`, else `pos`.
pub(crate) fn checkpoint_cursor(ckpt: &BinlogCheckpoint) -> u64 {
    if ckpt.pos == 0 {
        return 0;
    }
    if u32::try_from(ckpt.pos).is_ok() {
        if let Some(seq) = ckpt.file.rsplit_once('.').and_then(|(_, ext)| ext.parse::<u32>().ok()) {
            return (u64::from(seq) << 32) | ckpt.pos;
        }
    }
    ckpt.pos
}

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
/// JSON kind of a MySQL column type byte.
pub(crate) const fn mysql_kind(type_byte: u8) -> ColumnKind {
    match type_byte {
        0..=5 | 8 | 9 | 13 | 246 => ColumnKind::Number,
        245 => ColumnKind::Json,
        _ => ColumnKind::Text,
    }
}

/// JSON kind of a column from its `INFORMATION_SCHEMA` `COLUMN_TYPE`, such as `int(11) unsigned`.
pub fn mysql_kind_by_name(column_type: &str) -> ColumnKind {
    let low = column_type.to_ascii_lowercase();
    match low.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or_default() {
        // What `BOOLEAN` makes.
        "tinyint" if low == "tinyint(1)" => ColumnKind::Bool,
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
    pub(crate) heartbeat_every: Duration,
    pub(crate) server_heartbeat_every: Duration,
    pub(crate) peer_liveness_timeout: Duration,
    health_pubs: AtomicU64,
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
    /// Creates a processor where each table goes to its own index.
    pub fn new_multi(entries: TableEngines, checkpoint_path: Option<PathBuf>) -> io::Result<Self> {
        let targets = Targets::new(entries);
        let saved = checkpoint_path.as_deref().map(read_checkpoint).transpose()?.flatten();
        let checkpoint = saved.unwrap_or_default();
        let current_file = checkpoint.file.clone();
        let current_gtid = checkpoint.gtid.clone();
        let mut decoder = BinlogDecoder::new();
        decoder.set_tracked_tables(tracked_tables(&targets));
        Ok(Self {
            targets,
            table_columns: FxHashMap::default(),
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
            heartbeat_every: HEARTBEAT_EVERY,
            server_heartbeat_every: SERVER_HEARTBEAT_EVERY,
            peer_liveness_timeout: PEER_LIVENESS_TIMEOUT,
            health_pubs: AtomicU64::new(0),
            stats: CdcStats::default(),
        })
    }

    pub(crate) fn health_publications(&self) -> u64 {
        self.health_pubs.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn set_heartbeat_every(&mut self, every: Duration) {
        self.heartbeat_every = every;
    }

    #[cfg(test)]
    pub(crate) fn set_peer_liveness_timeout(&mut self, timeout: Duration) {
        self.peer_liveness_timeout = timeout;
    }

    #[cfg(test)]
    pub(crate) fn set_server_heartbeat_every(&mut self, every: Duration) {
        self.server_heartbeat_every = every;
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
        let had_unread = self.targets.is_unread();
        self.targets.read_followed(db)?;
        let synced = self.targets.take_synced();
        if !self.targets.is_unread() && had_unread {
            if let Some(at) = self.after_reading.take() {
                self.note_checkpoint(at);
                if self.last_save.is_none_or(|at| at.elapsed() >= SAVE_EVERY) {
                    self.save_checkpoint()?;
                }
            }
            self.publish_health(&synced);
        } else if synced.iter().any(|&s| s) {
            self.publish_health(&synced);
        }
        Ok(())
    }

    /// Publishes live writer health/staleness metadata into every managed engine's `state.shm`
    /// under each writer's health mutex. Every engine updates `heartbeat_ms` and `source_lsn`,
    /// while ONLY engines with `synced[idx] == true` advance `last_sync_ms`.
    /// Sticky comparison failures remain `Stale` across commits and stream reconnects until
    /// reconciliation succeeds.
    pub(crate) fn publish_health(&self, synced: &[bool]) {
        let now = now_unix_ms();
        let cursor = checkpoint_cursor(&self.checkpoint);
        let lsn = (cursor > 0).then_some(cursor);
        for (idx, engine) in self.targets.engines().iter().enumerate() {
            let sync_completed = synced.get(idx).copied().unwrap_or(false);
            engine.record_stream_health(true, WriterHealthState::Ready, now, sync_completed, lsn);
        }
        self.health_pubs.fetch_add(1, Ordering::Relaxed);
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
                            self.publish_health(&[]);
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
            BinlogEvent::Query { schema, query, escapes } => {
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
                    self.apply_truncate(&table?.key(&schema), header.next_position)?;
                } else {
                    self.apply_ddl(&schema, &ddl::read(trimmed, escapes), header.next_position)?;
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
                            "the XA transaction {xid} changes a followed table, which is not supported, because its rows are sent before it is committed. Change these tables in ordinary transactions, or set `every` on the source. To go on once `XA RECOVER` lists none: delete the .mysql-*.checkpoint files in `data_dir` and start again"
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
                self.reached(header.next_position, true)?;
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
                self.reached(header.next_position, true)?;
            }
            BinlogEvent::DeleteRows { table_id, rows } => {
                self.note_rows(table_id, rows.iter());
                for row in &rows {
                    if let Some((engine_idx, id)) = self.extract_engine_and_id(table_id, row)? {
                        self.targets.write(engine_idx, DocOp::Delete(id))?;
                        self.stats.deletes += 1;
                    }
                }
                self.reached(header.next_position, true)?;
            }
            BinlogEvent::Heartbeat => {
                // Heartbeat confirms server liveness and binlog position, never a completed sync.
                self.reached(header.next_position, false)?;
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
                        "talonsearch: the XA transaction {xid} was prepared before its changes were followed; if it changed a followed table, read that again"
                    );
                }
            }
        }
    }

    /// The binlog has no rows for what these statements do to a table.
    fn apply_ddl(&mut self, schema: &str, ddl: &Ddl, next_position: u32) -> io::Result<()> {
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
        let mut cleared = false;
        for key in gone {
            if self.targets.note_all_of(&key) {
                return Err(read_again(&format!("{key} was dropped, and a query needs it")));
            }
            let Some((_, engine_idx)) = self.targets.table(&key) else { continue };
            self.targets.clear(engine_idx)?;
            self.gone.insert(key);
            cleared = true;
        }
        if cleared {
            self.publish_ddl_clear(next_position)?;
        }
        Ok(())
    }

    fn apply_truncate(&mut self, key: &str, next_position: u32) -> io::Result<()> {
        self.targets.note_all_of(key);
        let Some((_, engine_idx)) = self.targets.table(key) else {
            return Ok(());
        };
        self.targets.clear(engine_idx)?;
        self.publish_ddl_clear(next_position)
    }

    /// Drains and publishes health for engines cleared by a standalone DDL event (`TRUNCATE`/`DROP`),
    /// advancing the binlog cursor only when idle and no followed query owes a read.
    fn publish_ddl_clear(&mut self, next_position: u32) -> io::Result<()> {
        if self.targets.is_idle() && next_position > 0 && !self.current_file.is_empty() {
            return self.reached(next_position, true);
        }
        let synced = self.targets.take_synced();
        if synced.iter().any(|&s| s) {
            self.publish_health(&synced);
        }
        Ok(())
    }

    fn commit_tx(&mut self, next_position: u32) -> io::Result<()> {
        self.targets.commit()?;
        self.stats.commits += 1;
        self.reached(next_position, true)
    }

    /// Notes a position in the current file, unless a transaction is open, and saves it now and then.
    fn reached(&mut self, next_position: u32, allow_sync: bool) -> io::Result<()> {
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
            if allow_sync {
                let synced = self.targets.take_synced();
                if synced.iter().any(|&s| s) {
                    self.publish_health(&synced);
                }
            }
            return Ok(());
        }
        self.arrived(at, allow_sync)
    }

    fn arrived(&mut self, at: BinlogCheckpoint, allow_sync: bool) -> io::Result<()> {
        self.note_checkpoint(at);
        if self.last_save.is_none_or(|at| at.elapsed() >= SAVE_EVERY) {
            self.save_checkpoint()?;
        }
        if allow_sync {
            let synced = self.targets.take_synced();
            self.publish_health(&synced);
        } else {
            self.publish_health(&[]);
        }
        Ok(())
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
                        "{SCHEMA_DRIFT} {key}: binlog TABLE_MAP has {} columns but cached metadata has {}",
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
                            "{SCHEMA_DRIFT} {key}: column {name} is {known}, but the binlog has type {sent} in its place"
                        ),
                    ));
                }
            }
            names.as_slice()
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("table {key} has no column metadata (set binlog_row_metadata=FULL)"),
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
        // The binlog does not say which `tinyint` is a `tinyint(1)`.
        let is_bool = |name: &String| {
            let at =
                self.table_columns.get(&key).and_then(|all| all.iter().position(|n| n == name));
            let known = at.and_then(|at| self.table_types.get(&key)?.get(at));
            known.is_some_and(|(known, _)| mysql_kind_by_name(known) == ColumnKind::Bool)
        };
        let have: Vec<Column> = cols_slice
            .iter()
            .enumerate()
            .map(|(i, name)| Column {
                name: name.clone(),
                kind: match tm.column_types.get(i) {
                    Some(1) if is_bool(name) => ColumnKind::Bool,
                    Some(t) => mysql_kind(*t),
                    None => ColumnKind::Text,
                },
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
    io::Error::new(io::ErrorKind::InvalidData, format!("{READ_AGAIN} {why}"))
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
    use talonsearch_core::TalonEngine;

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

        let make_map = |table: &str| TableMapping {
            schema: "app".into(),
            table: table.into(),
            soft_delete_col: Some("del".into()),
        };

        let mut proc = MysqlCdcProcessor::new_multi(
            vec![
                (make_map("laws"), Arc::clone(&laws_eng)),
                (make_map("guides"), Arc::clone(&guides_eng)),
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
            vec![(make_map("laws"), Arc::clone(&laws_eng))],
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
    /// MySQL writes `XA START` as a statement, and `one_phase` for a transaction that is complete.
    #[test]
    fn rows_of_an_xa_transaction_wait_for_its_commit() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_xa_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let map =
            TableMapping { schema: "app".into(), table: "t".into(), ..TableMapping::default() };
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

    #[test]
    fn commit_publishes_monotonic_binlog_cursor_and_health_to_live_reader() {
        struct NoRows;
        impl ReadRows for NoRows {
            fn wait_until_visible(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn rows(
                &mut self,
                _: &str,
                _: &mut talonsearch_cdc_common::followed::OnRow<'_>,
            ) -> io::Result<()> {
                Ok(())
            }
        }
        let c1 = checkpoint_cursor(&BinlogCheckpoint {
            file: "mysql-bin.000001".into(),
            pos: 531,
            ..BinlogCheckpoint::default()
        });
        let c2 = checkpoint_cursor(&BinlogCheckpoint {
            file: "mysql-bin.000001".into(),
            pos: 831,
            ..BinlogCheckpoint::default()
        });
        let c3 = checkpoint_cursor(&BinlogCheckpoint {
            file: "mysql-bin.000002".into(),
            pos: 4,
            ..BinlogCheckpoint::default()
        });
        assert!(c1 > 0 && c1 < c2 && c2 < c3, "{c1:#x} < {c2:#x} < {c3:#x}");

        let dir = std::env::temp_dir().join(format!("talon_mysql_health_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        let map =
            TableMapping { schema: "app".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let cols = &["id", "title", "body", "tenant_id", "del"];
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        proc.apply_raw_event(&table_map_frame(1, "app", "t", cols, 300)).unwrap();
        proc.apply_raw_event(&query_frame("app", "BEGIN", 400)).unwrap();
        proc.apply_raw_event(&write_rows_frame(1, &[encode_row(1, "mug", "b", 1, 0)], 500))
            .unwrap();
        proc.apply_raw_event(&xid_frame(1, 531)).unwrap();

        let h = reader.writer_health().expect("Xid commit must publish writer health");
        assert_eq!(h.state, WriterHealthState::Ready);
        assert!(h.heartbeat_ms > 0);
        assert!(h.last_sync_ms > 0);
        assert_eq!(h.source_lsn, c1);

        // Unchanged-position heartbeat (or stream acceptance) must preserve last_sync_ms.
        engine.set_writer_health(WriterHealthState::Ready, 100, 9_876_543, c1);
        proc.arrived(
            BinlogCheckpoint {
                file: "mysql-bin.000001".into(),
                pos: 531,
                ..BinlogCheckpoint::default()
            },
            false,
        )
        .unwrap();
        let h_hb = reader.writer_health().unwrap();
        assert_eq!(h_hb.last_sync_ms, 9_876_543);
        assert!(h_hb.heartbeat_ms > 100);
        assert_eq!(h_hb.source_lsn, c1);

        // Sticky comparison failure survives commit and stream reconnect until comparison succeeds.
        engine.record_comparison_health(false, h_hb.heartbeat_ms + 1);
        proc.apply_raw_event(&query_frame("app", "BEGIN", 700)).unwrap();
        proc.apply_raw_event(&write_rows_frame(1, &[encode_row(2, "cup", "b", 1, 0)], 800))
            .unwrap();
        proc.apply_raw_event(&xid_frame(2, 831)).unwrap();
        let h_stale = reader.writer_health().unwrap();
        assert_eq!(h_stale.state, WriterHealthState::Stale);
        assert_eq!(h_stale.source_lsn, c2);
        proc.publish_health(&[]);
        assert_eq!(reader.writer_health().unwrap().state, WriterHealthState::Stale);
        engine.record_comparison_health(true, h_stale.last_sync_ms + 10);
        assert_eq!(reader.writer_health().unwrap().state, WriterHealthState::Ready);

        // Polling an in-progress periodic comparison must NOT advance last_sync_ms.
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let q_dir =
            std::env::temp_dir().join(format!("talon_mysql_poll_cmp_{}", std::process::id()));
        let _ = fs::remove_dir_all(&q_dir);
        let q_eng = Arc::new(TalonEngine::create_empty(&q_dir, IndexSchema::default()).unwrap());
        q_eng.set_writer_health(WriterHealthState::Ready, 100, 7_777_777, c1);
        let mut q_proc = MysqlCdcProcessor::new_multi(Vec::new(), None).unwrap();
        q_proc.follow_query(FollowedQuery {
            engine: Arc::clone(&q_eng),
            query: "SELECT id FROM app.t".into(),
            dialect: talonsearch_cdc_common::followed::Dialect::MySql,
            tables: vec![talonsearch_cdc_common::followed::FollowedTable {
                schema: "app".into(),
                table: "t".into(),
                column: "id".into(),
            }],
            compare: Arc::new(move |_| {
                let _ = started_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
                Ok(true)
            }),
            compare_every: Duration::from_secs(3600),
            compare_in: Duration::ZERO,
        });
        q_proc.read_followed(&mut NoRows).unwrap();
        started_rx.recv().unwrap();
        q_proc.read_followed(&mut NoRows).unwrap();
        assert_eq!(
            q_eng.writer_health().unwrap().last_sync_ms,
            7_777_777,
            "polling an unfinished comparison must not advance last_sync_ms"
        );
        let _ = release_tx.send(());
        drop((q_proc, q_eng));
        let _ = fs::remove_dir_all(&q_dir);

        drop((proc, reader, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn advancing_heartbeat_updates_cursor_without_advancing_last_sync_ms() {
        let dir =
            std::env::temp_dir().join(format!("talon_mysql_hb_nosync_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let engine = Arc::new(TalonEngine::create_empty(&dir, IndexSchema::default()).unwrap());
        let reader = TalonEngine::open_read_only_live(&dir).unwrap();
        // Fresh session starts with last_sync_ms == 0, source_lsn == 0.
        engine.record_stream_health(false, WriterHealthState::Stale, 100, false, None);

        let map =
            TableMapping { schema: "app".into(), table: "t".into(), ..TableMapping::default() };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        let cols = &["id", "title", "body", "tenant_id", "del"];
        proc.apply_raw_event(&rotate_frame("mysql-bin.000007", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        proc.apply_raw_event(&table_map_frame(1, "app", "t", cols, 200)).unwrap();

        // Advancing Heartbeat updates cursor and heartbeat_ms while leaving last_sync_ms == 0.
        let hb_hdr = EventHeader {
            timestamp: 0,
            event_type: crate::binlog::EVENT_HEARTBEAT,
            server_id: 1,
            event_length: 19,
            next_position: 420,
            flags: 0,
        };
        proc.apply_event(&hb_hdr, BinlogEvent::Heartbeat).unwrap();
        let h1 = reader.writer_health().unwrap();
        assert_eq!(h1.state, WriterHealthState::Ready);
        assert!(h1.heartbeat_ms > 100);
        assert_eq!(h1.source_lsn, (7u64 << 32) | 0x01a4);
        assert_eq!(h1.last_sync_ms, 0, "advancing heartbeat must leave last_sync_ms at 0");

        // Advancing Heartbeat also preserves a seeded non-zero last_sync_ms.
        let seeded_sync = 1_700_000_000_000u64;
        engine.set_writer_health(WriterHealthState::Ready, 100, seeded_sync, h1.source_lsn);
        let hb_hdr2 = EventHeader { next_position: 840, ..hb_hdr };
        proc.apply_event(&hb_hdr2, BinlogEvent::Heartbeat).unwrap();
        let h2 = reader.writer_health().unwrap();
        assert_eq!(h2.source_lsn, (7u64 << 32) | 0x0348);
        assert!(h2.heartbeat_ms > 100);
        assert_eq!(h2.last_sync_ms, seeded_sync, "advancing heartbeat must preserve last_sync_ms");

        // Subsequent applied mapped-row commit advances last_sync_ms and cursor.
        proc.apply_raw_event(&query_frame("app", "BEGIN", 900)).unwrap();
        proc.apply_raw_event(&write_rows_frame(1, &[encode_row(1, "mug", "b", 1, 0)], 960))
            .unwrap();
        proc.apply_raw_event(&xid_frame(1, 1024)).unwrap();
        let h3 = reader.writer_health().unwrap();
        assert_eq!(h3.source_lsn, (7u64 << 32) | 0x0400);
        assert!(h3.last_sync_ms > seeded_sync, "applied commit must advance last_sync_ms");

        drop((proc, reader, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_engine_last_sync_ms_ignores_unrelated_commits_and_isolates_indexes() {
        let root = std::env::temp_dir().join(format!("talon_mysql_two_idx_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng0 = Arc::new(
            TalonEngine::create_empty(&root.join("idx0"), IndexSchema::default()).unwrap(),
        );
        let eng1 = Arc::new(
            TalonEngine::create_empty(&root.join("idx1"), IndexSchema::default()).unwrap(),
        );
        let r0 = TalonEngine::open_read_only_live(&root.join("idx0")).unwrap();
        let r1 = TalonEngine::open_read_only_live(&root.join("idx1")).unwrap();
        let seeded0 = 1_700_000_000_100u64;
        let seeded1 = 1_700_000_000_200u64;
        let init_cursor = (7u64 << 32) | 0x0064;
        eng0.set_writer_health(WriterHealthState::Ready, 100, seeded0, init_cursor);
        eng1.set_writer_health(WriterHealthState::Ready, 100, seeded1, init_cursor);

        let m0 =
            TableMapping { schema: "app".into(), table: "t0".into(), ..TableMapping::default() };
        let m1 =
            TableMapping { schema: "app".into(), table: "t1".into(), ..TableMapping::default() };
        let mut proc = MysqlCdcProcessor::new_multi(
            vec![(m0, Arc::clone(&eng0)), (m1, Arc::clone(&eng1))],
            None,
        )
        .unwrap();
        let cols = &["id", "title", "body", "tenant_id", "del"];
        proc.apply_raw_event(&rotate_frame("mysql-bin.000007", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        proc.apply_raw_event(&table_map_frame(1, "app", "t0", cols, 0x0120)).unwrap();
        proc.apply_raw_event(&table_map_frame(2, "app", "t1", cols, 0x0160)).unwrap();

        // (a) Bare/unrelated XID commit advances cursor + heartbeat on BOTH indexes while preserving last_sync_ms.
        proc.apply_raw_event(&xid_frame(1, 0x0200)).unwrap();
        let a0 = r0.writer_health().unwrap();
        let a1 = r1.writer_health().unwrap();
        assert_eq!(a0.source_lsn, (7u64 << 32) | 0x0200);
        assert_eq!(a1.source_lsn, (7u64 << 32) | 0x0200);
        assert!(a0.heartbeat_ms > 100 && a1.heartbeat_ms > 100);
        assert_eq!(a0.last_sync_ms, seeded0, "unrelated XID must preserve index 0 last_sync_ms");
        assert_eq!(a1.last_sync_ms, seeded1, "unrelated XID must preserve index 1 last_sync_ms");

        // (b) Mapped write to index 0 advances ONLY index 0's last_sync_ms while preserving index 1's last_sync_ms.
        proc.apply_raw_event(&query_frame("app", "BEGIN", 0x0280)).unwrap();
        proc.apply_raw_event(&write_rows_frame(1, &[encode_row(1, "hello", "b", 1, 0)], 0x02c0))
            .unwrap();
        proc.apply_raw_event(&xid_frame(2, 0x0300)).unwrap();
        let b0 = r0.writer_health().unwrap();
        let b1 = r1.writer_health().unwrap();
        assert_eq!(b0.source_lsn, (7u64 << 32) | 0x0300);
        assert_eq!(b1.source_lsn, (7u64 << 32) | 0x0300);
        assert!(b0.last_sync_ms > seeded0, "write to index 0 must advance index 0 last_sync_ms");
        assert_eq!(
            b1.last_sync_ms, seeded1,
            "write to index 0 must NOT advance index 1 last_sync_ms"
        );

        drop((proc, r0, r1, eng0, eng1));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn periodic_comparison_sibling_write_and_ddl_clear_publish_immediately() {
        struct NoRows;
        impl ReadRows for NoRows {
            fn wait_until_visible(&mut self) -> io::Result<()> {
                Ok(())
            }
            fn rows(
                &mut self,
                _: &str,
                _: &mut talonsearch_cdc_common::followed::OnRow<'_>,
            ) -> io::Result<()> {
                Ok(())
            }
        }

        let root =
            std::env::temp_dir().join(format!("talon_mysql_sibling_ddl_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let eng_b =
            Arc::new(TalonEngine::create_empty(&root.join("b"), IndexSchema::default()).unwrap());
        let eng_a =
            Arc::new(TalonEngine::create_empty(&root.join("a"), IndexSchema::default()).unwrap());
        let r_b = TalonEngine::open_read_only_live(&root.join("b")).unwrap();
        let r_a = TalonEngine::open_read_only_live(&root.join("a")).unwrap();

        let map_b =
            TableMapping { schema: "app".into(), table: "b".into(), ..TableMapping::default() };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map_b, Arc::clone(&eng_b))], None).unwrap();
        let (cmp_done_tx, cmp_done_rx) = std::sync::mpsc::channel();
        proc.follow_query(FollowedQuery {
            engine: Arc::clone(&eng_a),
            query: "SELECT id, title FROM app.a".into(),
            dialect: talonsearch_cdc_common::followed::Dialect::MySql,
            tables: vec![talonsearch_cdc_common::followed::FollowedTable {
                schema: "app".into(),
                table: "a".into(),
                column: "id".into(),
            }],
            compare: Arc::new(move |_| {
                let _ = cmp_done_tx.send(());
                Ok(true)
            }),
            compare_every: Duration::from_secs(3600),
            compare_in: Duration::ZERO,
        });

        let cols = &["id", "title", "body", "tenant_id", "del"];
        proc.record_checkpoint(BinlogCheckpoint {
            file: "mysql-bin.000007".into(),
            pos: 0x0100,
            ..BinlogCheckpoint::default()
        })
        .unwrap();
        proc.apply_raw_event(&rotate_frame("mysql-bin.000007", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        proc.apply_raw_event(&table_map_frame(1, "app", "b", cols, 0x0120)).unwrap();

        let seeded_b = 1_700_000_000_100u64;
        let seeded_a = 1_700_000_000_200u64;
        let init_cursor = (7u64 << 32) | 0x0100;
        eng_b.set_writer_health(WriterHealthState::Ready, 100, seeded_b, init_cursor);
        eng_a.set_writer_health(WriterHealthState::Ready, 100, seeded_a, init_cursor);

        // (a) Periodic comparison on A drains synced immediately so a later commit on B preserves A's last_sync_ms.
        proc.read_followed(&mut NoRows).unwrap();
        cmp_done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while r_a.writer_health().unwrap().last_sync_ms == seeded_a && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
            proc.read_followed(&mut NoRows).unwrap();
        }
        let a_after_cmp = r_a.writer_health().unwrap().last_sync_ms;
        assert!(a_after_cmp > seeded_a, "periodic comparison must advance A's last_sync_ms");
        assert_eq!(r_b.writer_health().unwrap().last_sync_ms, seeded_b);

        std::thread::sleep(Duration::from_millis(15));
        proc.apply_raw_event(&query_frame("app", "BEGIN", 0x0140)).unwrap();
        proc.apply_raw_event(&write_rows_frame(1, &[encode_row(1, "one", "b", 1, 0)], 0x0160))
            .unwrap();
        proc.apply_raw_event(&xid_frame(1, 0x0200)).unwrap();
        assert_eq!(
            r_a.writer_health().unwrap().last_sync_ms,
            a_after_cmp,
            "sibling commit on B must NOT re-timestamp A after A's periodic comparison"
        );
        let b_after_write1 = r_b.writer_health().unwrap().last_sync_ms;
        assert!(b_after_write1 > seeded_b);
        assert_eq!(r_b.writer_health().unwrap().source_lsn, (7u64 << 32) | 0x0200);

        // (b) Standalone DDL TRUNCATE on mapped B publishes B's last_sync_ms immediately; subsequent heartbeat & unrelated XID preserve it.
        std::thread::sleep(Duration::from_millis(15));
        proc.apply_raw_event(&query_frame("app", "TRUNCATE TABLE b", 0x0240)).unwrap();
        let b_after_trunc = r_b.writer_health().unwrap();
        assert!(
            b_after_trunc.last_sync_ms > b_after_write1,
            "TRUNCATE must advance B's last_sync_ms"
        );
        assert_eq!(b_after_trunc.source_lsn, (7u64 << 32) | 0x0240);
        assert_eq!(r_a.writer_health().unwrap().last_sync_ms, a_after_cmp);

        std::thread::sleep(Duration::from_millis(15));
        let hb_hdr = EventHeader {
            timestamp: 0,
            event_type: crate::binlog::EVENT_HEARTBEAT,
            server_id: 1,
            event_length: 19,
            next_position: 0x0260,
            flags: 0,
        };
        proc.apply_event(&hb_hdr, BinlogEvent::Heartbeat).unwrap();
        proc.apply_raw_event(&xid_frame(2, 0x0280)).unwrap();
        assert_eq!(
            r_b.writer_health().unwrap().last_sync_ms,
            b_after_trunc.last_sync_ms,
            "heartbeat and unrelated XID after TRUNCATE must preserve B's last_sync_ms"
        );
        assert_eq!(r_b.writer_health().unwrap().source_lsn, (7u64 << 32) | 0x0280);

        // (c) Mapped write on B during an owed comparison on A advances B's last_sync_ms immediately
        // while keeping the shared cursor unchanged at 0x0280.
        std::thread::sleep(Duration::from_millis(15));
        proc.apply_raw_event(&query_frame("app", "TRUNCATE TABLE a", 0x02a0)).unwrap();
        proc.apply_raw_event(&query_frame("app", "BEGIN", 0x02c0)).unwrap();
        proc.apply_raw_event(&write_rows_frame(1, &[encode_row(2, "two", "b", 1, 0)], 0x02e0))
            .unwrap();
        proc.apply_raw_event(&xid_frame(3, 0x0300)).unwrap();
        let b_during = r_b.writer_health().unwrap();
        let a_during = r_a.writer_health().unwrap();
        assert!(
            b_during.last_sync_ms > b_after_trunc.last_sync_ms,
            "mapped write on B during owed comparison on A must advance B's last_sync_ms immediately"
        );
        assert_eq!(
            a_during.last_sync_ms, a_after_cmp,
            "owed comparison on A must not advance A's last_sync_ms before completion"
        );
        assert_eq!(
            b_during.source_lsn,
            (7u64 << 32) | 0x0280,
            "shared cursor must stay deferred while A is unread"
        );
        assert_eq!(
            a_during.source_lsn,
            (7u64 << 32) | 0x0280,
            "shared cursor must stay deferred while A is unread"
        );

        // (d) Standalone DROP TABLE on mapped B during an owed comparison on A publishes B's clear immediately
        // without advancing the deferred cursor, and a subsequent unrelated XID preserves B's last_sync_ms.
        std::thread::sleep(Duration::from_millis(15));
        proc.apply_raw_event(&query_frame("app", "DROP TABLE b", 0x0320)).unwrap();
        let b_after_drop = r_b.writer_health().unwrap();
        assert!(
            b_after_drop.last_sync_ms > b_during.last_sync_ms,
            "DROP TABLE must advance B's last_sync_ms immediately"
        );
        assert_eq!(
            b_after_drop.source_lsn,
            (7u64 << 32) | 0x0280,
            "DROP TABLE during owed comparison must keep shared cursor deferred"
        );
        std::thread::sleep(Duration::from_millis(15));
        proc.apply_raw_event(&xid_frame(4, 0x0340)).unwrap();
        assert_eq!(
            r_b.writer_health().unwrap().last_sync_ms,
            b_after_drop.last_sync_ms,
            "unrelated XID after DROP TABLE must preserve B's last_sync_ms"
        );

        drop((proc, r_a, r_b, eng_a, eng_b));
        let _ = fs::remove_dir_all(&root);
    }
}
