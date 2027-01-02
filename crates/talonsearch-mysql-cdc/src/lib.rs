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
use talonsearch_cdc_common::{write_atomic_file, TableEngines};
use talonsearch_cdc_common::{Column, ColumnKind, RowLayout, RowReader};
pub use talonsearch_cdc_common::{RowPredicate, TableMapping};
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
    label: String,
    engine_idx: usize,
    reader: Arc<RowReader>,
    layout: RowLayout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowFilterStatus {
    Included,
    Excluded,
    /// At least one filter column (`soft_delete` or `source.where`) was omitted from `present_bm`.
    Incomplete,
}

/// Returns `true` when MySQL/MariaDB `CHARACTER_SET_NAME` is supported for live `source.where`
/// value predicates (empty for non-character columns, `ascii`, or `utf8*`).
pub fn is_supported_where_charset(charset: &str) -> bool {
    charset.is_empty()
        || charset.eq_ignore_ascii_case("ascii")
        || charset.to_ascii_lowercase().starts_with("utf8")
}

/// Returns a reason string when a MySQL/MariaDB `COLUMN_TYPE` is unsupported for live
/// `source.where` value predicates (`BINARY`/`VARBINARY`/`*BLOB`, `BIT`, `UUID`/`INET4`/`INET6`/
/// `VECTOR`/spatial `GEOMETRY*`, MariaDB `COMPRESSED`, `ZEROFILL`, `FLOAT`/`DOUBLE`/`REAL`, or
/// `YEAR` columns whose SQL text formatting can differ from binlog decoding), or `None` when
/// supported.
pub fn unsupported_where_column_type(column_type: &str) -> Option<&'static str> {
    if is_unsupported_binlog_where_type(column_type) {
        return Some("binlog-unsupported column type");
    }
    let low = column_type.to_ascii_lowercase();
    let base = low.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default();
    if matches!(base, "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob") {
        return Some("binary/blob column type");
    }
    if base == "bit" {
        return Some("BIT column type");
    }
    if matches!(
        base,
        "uuid"
            | "inet4"
            | "inet6"
            | "geometry"
            | "point"
            | "linestring"
            | "polygon"
            | "multipoint"
            | "multilinestring"
            | "multipolygon"
            | "geometrycollection"
            | "geomcollection"
    ) {
        return Some("binary-encoded column type");
    }
    if matches!(base, "float" | "double" | "real") {
        return Some("floating-point column type");
    }
    if base == "year" {
        return Some("YEAR column type");
    }
    if !matches!(base, "enum" | "set")
        && low.split(|c: char| !c.is_ascii_alphabetic()).any(|word| word == "zerofill")
    {
        return Some("ZEROFILL numeric column type");
    }
    None
}

/// Returns `true` when a MySQL/MariaDB `COLUMN_TYPE` cannot be decoded by the binlog row decoder
/// at all (MySQL `VECTOR` wire type `242` or MariaDB `COMPRESSED` column wire types `140`/`141`),
/// so live filtered tables containing such a column anywhere in the table must be rejected up
/// front (use `every` polling instead).
pub fn is_unsupported_binlog_where_type(column_type: &str) -> bool {
    let low = column_type.to_ascii_lowercase();
    let base = low.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default();
    if base == "vector" {
        return true;
    }
    !matches!(base, "enum" | "set")
        && low.split(|c: char| !c.is_ascii_alphabetic()).any(|word| word == "compressed")
}

pub fn unsupported_where_binlog_type_error(label: &str, col: &str, column_type: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{label}: column `{col}` has unsupported MySQL column type `{column_type}` that cannot be decoded from binlog row images; set `every` to poll instead"
        ),
    )
}

/// Returns `true` when MySQL/MariaDB `INFORMATION_SCHEMA.COLUMNS.EXTRA` marks a `VIRTUAL
/// GENERATED` column (whose value may be omitted from binlog row images even under
/// `binlog_row_image=FULL`).
pub fn is_virtual_generated_extra(extra: &str) -> bool {
    extra.to_ascii_lowercase().contains("virtual generated")
}

/// Returns `true` ONLY when `err` carries MySQL/MariaDB numeric server error code `1146`
/// (`ER_NO_SUCH_TABLE`). Never matches generic `SQLSTATE 42S02` (which MariaDB also emits for
/// error `1932` "Table ... doesn't exist in engine"), access-denied errors (`1142`/`1044`/
/// `1143`), or operational errors.
pub fn is_mysql_no_such_table_error(err: &io::Error) -> bool {
    let msg = err.to_string();
    msg.contains("MySQL error 1146 ") || msg.contains("MySQL error 1146:")
}

/// Returns a reason string when a MySQL/MariaDB document-ID column can lose distinctness under
/// UTF-8 decoding (`BINARY`/`VARBINARY`/`*BLOB`, `BIT`, `binary` charset, or non-UTF-8/non-ASCII
/// text charsets where `from_utf8_lossy` could collapse distinct raw byte keys such as `X'FE'` and
/// `X'FF'` into the same document ID). Enforced for BOTH live CDC and polled `every` / manual
/// `sync` copies of filtered tables.
pub fn unsupported_mysql_lossless_id_column(
    column_type: &str,
    charset: Option<&str>,
) -> Option<&'static str> {
    let low = column_type.to_ascii_lowercase();
    let base = low.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default();
    if matches!(base, "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob") {
        return Some("binary/blob column type");
    }
    if base == "bit" {
        return Some("BIT column type");
    }
    if matches!(
        base,
        "vector"
            | "geometry"
            | "point"
            | "linestring"
            | "polygon"
            | "multipoint"
            | "multilinestring"
            | "multipolygon"
            | "geometrycollection"
            | "geomcollection"
    ) {
        return Some("binary-encoded column type");
    }
    if let Some(cs) = charset.filter(|cs| !cs.is_empty()) {
        if !is_supported_where_charset(cs) {
            return Some("non-UTF-8/binary character set");
        }
    } else if matches!(base, "char" | "varchar" | "tinytext" | "text" | "mediumtext" | "longtext") {
        return Some("binary/unspecified character set");
    }
    None
}

/// Returns a reason string when a MySQL/MariaDB document-ID column cannot safely guarantee
/// one-to-one document ownership on a live filtered table: includes all lossy binary/non-UTF-8
/// types from [`unsupported_mysql_lossless_id_column`] PLUS types whose SQL text-protocol
/// formatting can differ from binlog decoding (`UUID`/`INET4`/`INET6`, `ZEROFILL`,
/// `FLOAT`/`DOUBLE`/`REAL`, `YEAR`).
pub fn unsupported_where_id_column(
    column_type: &str,
    charset: Option<&str>,
) -> Option<&'static str> {
    if let Some(reason) = unsupported_mysql_lossless_id_column(column_type, charset) {
        return Some(reason);
    }
    if is_unsupported_binlog_where_type(column_type) {
        return Some("binlog-unsupported column type");
    }
    let low = column_type.to_ascii_lowercase();
    let base = low.split(|c: char| !c.is_ascii_alphanumeric()).next().unwrap_or_default();
    if matches!(base, "uuid" | "inet4" | "inet6") {
        return Some("binary-encoded column type");
    }
    if matches!(base, "float" | "double" | "real") {
        return Some("floating-point column type");
    }
    if base == "year" {
        return Some("YEAR column type");
    }
    if !matches!(base, "enum" | "set")
        && low.split(|c: char| !c.is_ascii_alphabetic()).any(|word| word == "zerofill")
    {
        return Some("ZEROFILL numeric column type");
    }
    None
}

pub fn unsupported_where_id_column_error(
    label: &str,
    col: &str,
    column_type: &str,
    reason: &str,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{label}: document ID column `{col}` has unsupported MySQL {reason} `{column_type}`; filtered tables require an integer (non-ZEROFILL) or UTF-8/ASCII text document ID column so distinct keys cannot collide or format differently between copy and binlog"
        ),
    )
}

/// Returns `true` when the MySQL/MariaDB server version string (`SELECT VERSION()` / handshake
/// banner) is affected by InnoDB omitting foreign-key cascade/set-null row changes from the binlog
/// (all MariaDB versions and MySQL < 9.6, plus unparseable versions conservatively).
pub fn mysql_version_omits_fk_binlog_events(version: &str) -> bool {
    if version.to_ascii_lowercase().contains("mariadb") {
        return true;
    }
    let mut nums = version.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty());
    let (Some(major), Some(minor)) = (
        nums.next().and_then(|s| s.parse::<u32>().ok()),
        nums.next().and_then(|s| s.parse::<u32>().ok()),
    ) else {
        return true;
    };
    (major, minor) < (9, 6)
}

/// Returns `true` when a MySQL/MariaDB foreign-key `DELETE_RULE` or `UPDATE_RULE` can mutate a
/// child table's `source.where` predicate or document-ID column without emitting a binlog row
/// event on the child.
pub fn is_mutating_fk_rule(rule: &str) -> bool {
    matches!(rule.trim().to_ascii_uppercase().as_str(), "SET NULL" | "CASCADE" | "SET DEFAULT")
}

pub fn unsupported_where_fk_delete_cascade_error(
    label: &str,
    col: &str,
    constraint: &str,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{label}: foreign key `{constraint}` on `{col}` has ON DELETE CASCADE, which MariaDB and MySQL < 9.6 can apply without emitting a binlog row event; remove the cascading delete or set `every` to poll instead"
        ),
    )
}

pub fn unsupported_where_fk_action_error(
    label: &str,
    target_desc: &str,
    constraint: &str,
    action: &str,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{label}: {target_desc} is referenced by foreign key `{constraint}` with {action}, which MariaDB and MySQL < 9.6 can apply without emitting a binlog row event; remove the cascading/SET NULL/SET DEFAULT action or set `every` to poll instead"
        ),
    )
}

/// Evaluates `INFORMATION_SCHEMA` foreign-key rows `(column_name, constraint_name, delete_rule,
/// update_rule)` for a live filtered MySQL/MariaDB table, shared between CLI preflight and binlog
/// startup introspection.
///
/// On servers where InnoDB omits foreign-key cascade/set-null row changes from the binlog
/// (`MariaDB` and `MySQL < 9.6`):
/// - `ON DELETE CASCADE` on **any** column of the table is rejected (silently deletes matching
///   rows).
/// - Value-mutating actions (`ON DELETE SET NULL`/`SET DEFAULT` and `ON UPDATE
///   CASCADE`/`SET NULL`/`SET DEFAULT`) on any `source.where` predicate column, the document-ID
///   column (`id_col`), `soft_delete`, or any mapped document column (`mapped_cols`) are rejected
///   (silently mutate membership, document identity, or indexed content).
pub fn mysql_where_fk_problems<'a, I>(
    label: &str,
    id_col: &str,
    where_cols: &[&str],
    mapped_cols: &[&str],
    server_version: &str,
    rows: I,
) -> Vec<String>
where
    I: IntoIterator<Item = (&'a str, &'a str, &'a str, &'a str)>,
{
    if !mysql_version_omits_fk_binlog_events(server_version) {
        return Vec::new();
    }
    let mut seen_cascades = std::collections::BTreeSet::new();
    let mut problems = Vec::new();
    for (col, constraint, del_rule, upd_rule) in rows {
        if del_rule.trim().eq_ignore_ascii_case("CASCADE") {
            if seen_cascades.insert(constraint.to_ascii_lowercase()) {
                problems.push(
                    unsupported_where_fk_delete_cascade_error(label, col, constraint).to_string(),
                );
            }
            continue;
        }
        let is_where_col = where_cols.iter().any(|c| c.eq_ignore_ascii_case(col));
        let is_id_col = col.eq_ignore_ascii_case(id_col);
        let is_mapped_col = mapped_cols.iter().any(|c| c.eq_ignore_ascii_case(col));
        if !is_where_col && !is_id_col && !is_mapped_col {
            continue;
        }
        let mut actions = Vec::new();
        if is_mutating_fk_rule(del_rule) {
            actions.push(format!("ON DELETE {del_rule}"));
        }
        if is_mutating_fk_rule(upd_rule) {
            actions.push(format!("ON UPDATE {upd_rule}"));
        }
        if !actions.is_empty() {
            let target_desc = if is_where_col {
                format!("`where.{col}`")
            } else if is_id_col {
                format!("document ID column `{col}`")
            } else {
                format!("mapped column `{col}`")
            };
            problems.push(
                unsupported_where_fk_action_error(
                    label,
                    &target_desc,
                    constraint,
                    &actions.join(" / "),
                )
                .to_string(),
            );
        }
    }
    problems
}

pub fn unsupported_where_virtual_generated_error(
    label: &str,
    col: &str,
    is_where_col: bool,
) -> io::Error {
    let target =
        if is_where_col { format!("`where.{col}`") } else { format!("mapped column `{col}`") };
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{label}: {target} is a MySQL VIRTUAL GENERATED column, whose values may be omitted from binlog row images even with binlog_row_image=FULL; materialize it as STORED GENERATED or set `every` to poll instead"
        ),
    )
}

pub(crate) fn unsupported_where_charset_error(label: &str, col: &str, charset: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{label}: `where.{col}` uses MySQL character set `{charset}`; `where` value predicates on live MySQL tables require UTF-8 or ASCII columns (utf8mb4, utf8mb3, utf8, or ascii), or set `every` to poll instead"
        ),
    )
}

pub(crate) fn unsupported_where_column_type_error(
    label: &str,
    col: &str,
    column_type: &str,
    reason: &str,
) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "{label}: `where.{col}` has unsupported MySQL {reason} `{column_type}`; `where` value predicates on live MySQL tables cannot use BINARY/VARBINARY/BLOB, ZEROFILL, FLOAT/DOUBLE/REAL, or YEAR columns (use `exists` only, or set `every` to poll instead)"
        ),
    )
}

/// The error when a file of the binlog is newer than the position in it, as after `RESET MASTER`. The names of
/// the files begin again then, so the position would be one of other changes.
pub const BINLOG_BEGAN_AGAIN: &str = "the binlog began again";

/// How the error starts when a change does not fit the columns that the server had at the start.
pub const SCHEMA_DRIFT: &str = "schema drift detected on";
/// How the error starts when a table got rows, or lost some, that the binlog does not have.
pub const READ_AGAIN: &str = "a table must be read again:";

/// In the error of a change that lacks columns, which begins with `READ_AGAIN`.
pub const ROW_IMAGE: &str = "omitted required columns";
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
    /// Lowercased `VIRTUAL GENERATED` column names per table (`schema.table`).
    virtual_cols: FxHashMap<String, FxHashSet<String>>,
    /// Prepared XA transactions that change no followed table.
    prepared: FxHashSet<String>,
    /// Tables that were dropped since their columns were read.
    gone: FxHashSet<String>,
    /// Filtered tables that were absent/moved away or altered and must trigger `READ_AGAIN`
    /// (full startup ownership and predicate revalidation) if recreated or seen again, even after
    /// `set_table_metadata` loads column metadata.
    needs_revalidation: FxHashSet<String>,
    /// `true` when MySQL/MariaDB reports `@@global.lower_case_table_names != 0`, so DDL and
    /// `TABLE_MAP` lookups match `schema.table` ASCII-case-insensitively.
    case_insensitive_tables: bool,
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
            virtual_cols: FxHashMap::default(),
            prepared: FxHashSet::default(),
            gone: FxHashSet::default(),
            needs_revalidation: FxHashSet::default(),
            case_insensitive_tables: false,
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
                // A writer with another `binlog_row_image` leaves columns out, which is not NULL.
                let is_left_out = column
                    .at
                    .is_some_and(|at| matches!(row.get(at), None | Some(RowValue::Omitted)));
                if is_left_out || value.is_some_and(|v| is_unsure(&v, charset)) {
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
        let raw_key = format!("{schema}.{table}");
        let key = self.canonical_target_key(&raw_key).unwrap_or(raw_key);
        self.gone.remove(&key);
        self.table_columns.insert(key.clone(), columns);
        let types = column_types.into_iter().map(|t| {
            let types = binlog_types(&t);
            (t, types)
        });
        self.table_types.insert(key, types.collect());
        self.decoder.set_table_unsigned(schema, table, unsigned_flags);
        self.decoder.set_table_labels(schema, table, labels);
    }

    pub(crate) fn set_charsets(&mut self, key: &str, charsets: Vec<(String, String)>) {
        let key = self.canonical_target_key(key).unwrap_or_else(|| key.to_owned());
        let map: FxHashMap<String, String> = charsets
            .into_iter()
            .map(|(col, cs)| (col.to_lowercase(), cs.to_ascii_lowercase()))
            .collect();
        self.charsets.insert(key, map);
    }

    pub(crate) fn set_virtual_columns(&mut self, key: &str, virtual_cols: Vec<String>) {
        let key = self.canonical_target_key(key).unwrap_or_else(|| key.to_owned());
        if virtual_cols.is_empty() {
            self.virtual_cols.remove(&key);
        } else {
            self.virtual_cols
                .insert(key, virtual_cols.into_iter().map(|c| c.to_ascii_lowercase()).collect());
        }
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
                    let altered = ddl::altered_table(trimmed, escapes);
                    self.apply_ddl(
                        &schema,
                        &ddl::read(trimmed, escapes),
                        altered,
                        header.next_position,
                    )?;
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
                if self.resolved.contains_key(&table_id) {
                    for row in &rows {
                        match self.check_row_filter(table_id, row) {
                            Some((_, RowFilterStatus::Incomplete)) => {
                                return Err(self.incomplete_row_image_error(table_id, "INSERT"));
                            }
                            Some((_, RowFilterStatus::Included))
                                if self.has_omitted_mapped_column(table_id, row) =>
                            {
                                return Err(self.incomplete_row_image_error(table_id, "INSERT"));
                            }
                            _ => {}
                        }
                    }
                }
                self.note_rows(table_id, rows.iter());
                for row in &rows {
                    if let Some((engine_idx, RowFilterStatus::Included)) =
                        self.check_row_filter(table_id, row)
                    {
                        if let Some(doc) = self.or_skip(table_id, self.row_to_doc(table_id, row))? {
                            self.targets.write(engine_idx, DocOp::Upsert(doc))?;
                            self.stats.inserts += 1;
                        }
                    }
                }
                self.reached(header.next_position, true)?;
            }
            BinlogEvent::UpdateRows { table_id, rows } => {
                if self.resolved.contains_key(&table_id) {
                    for (before, after) in &rows {
                        let Some((_, after_status)) = self.check_row_filter(table_id, after) else {
                            continue;
                        };
                        if after_status == RowFilterStatus::Incomplete
                            || (after_status == RowFilterStatus::Included
                                && self.has_omitted_mapped_column(table_id, after))
                        {
                            return Err(
                                self.incomplete_row_image_error(table_id, "UPDATE after-image")
                            );
                        }
                        if matches!(
                            self.check_row_filter(table_id, before),
                            Some((_, RowFilterStatus::Incomplete))
                        ) || self.resolved.get(&table_id).is_some_and(|t| {
                            matches!(
                                before.get(t.layout.id_index()),
                                None | Some(RowValue::Omitted)
                            )
                        }) {
                            return Err(
                                self.incomplete_row_image_error(table_id, "UPDATE before-image")
                            );
                        }
                    }
                }
                self.note_rows(table_id, rows.iter().flat_map(|(before, after)| [before, after]));
                for (before, after) in &rows {
                    let Some((engine_idx, after_status)) = self.check_row_filter(table_id, after)
                    else {
                        continue;
                    };
                    let after_excluded = after_status == RowFilterStatus::Excluded;
                    let before_excluded = matches!(
                        self.check_row_filter(table_id, before),
                        Some((_, RowFilterStatus::Excluded))
                    );
                    let old_id = if before_excluded {
                        None
                    } else {
                        // One that no document can have was never indexed.
                        self.extract_engine_and_id(table_id, before)
                            .ok()
                            .flatten()
                            .map(|(_, id)| id)
                    };
                    if after_excluded {
                        if before_excluded {
                            // Excluded -> excluded: this row was not indexed, so do not emit a
                            // delete (which could also delete a matching doc sharing the ID).
                            continue;
                        }
                        let new_id = self
                            .extract_engine_and_id(table_id, after)
                            .ok()
                            .flatten()
                            .map(|(_, id)| id);
                        let mut deleted = false;
                        if let Some(old_id) = old_id {
                            if new_id.as_ref() != Some(&old_id) {
                                self.targets.write(engine_idx, DocOp::Delete(old_id))?;
                                deleted = true;
                            }
                        }
                        if let Some(new_id) = new_id {
                            self.targets.write(engine_idx, DocOp::Delete(new_id))?;
                            deleted = true;
                        }
                        if deleted {
                            self.stats.deletes += 1;
                        }
                        continue;
                    }
                    let new_id = self.extract_engine_and_id(table_id, after);
                    let new_id = self.or_skip(table_id, new_id)?.map(|(_, id)| id);
                    if let Some(old_id) = old_id.filter(|oid| Some(oid) != new_id.as_ref()) {
                        self.targets.write(engine_idx, DocOp::Delete(old_id))?;
                    }
                    let Some(new_id) = new_id else { continue };
                    if let Some(doc) = self.or_skip(table_id, self.row_to_doc(table_id, after))? {
                        self.targets.write(engine_idx, DocOp::Upsert(doc))?;
                        self.stats.updates += 1;
                    } else {
                        self.targets.write(engine_idx, DocOp::Delete(new_id))?;
                    }
                }
                self.reached(header.next_position, true)?;
            }
            BinlogEvent::DeleteRows { table_id, rows } => {
                self.note_rows(table_id, rows.iter());
                for row in &rows {
                    // Only skip DELETE when every filter column was present in `present_bm` and
                    // conclusively evaluated to excluded. When a filter column was omitted (e.g.,
                    // key-only DELETE from `binlog_row_image=MINIMAL`), document-ID uniqueness
                    // makes emitting `DocOp::Delete(id)` safe and prevents stale documents.
                    if let Some((_, RowFilterStatus::Excluded)) =
                        self.check_row_filter(table_id, row)
                    {
                        continue;
                    }
                    match self.extract_engine_and_id(table_id, row) {
                        Ok(Some((engine_idx, id))) => {
                            self.targets.write(engine_idx, DocOp::Delete(id))?;
                            self.stats.deletes += 1;
                        }
                        Err(_)
                            if self.resolved.get(&table_id).is_some_and(|t| {
                                matches!(
                                    row.get(t.layout.id_index()),
                                    None | Some(RowValue::Omitted)
                                )
                            }) =>
                        {
                            return Err(self.incomplete_row_image_error(table_id, "DELETE"));
                        }
                        // No document can have this ID, so the row was never indexed.
                        Ok(None) | Err(_) => {}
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

    fn evict_table_metadata(&mut self, key: &str) {
        self.table_columns.remove(key);
        self.table_types.remove(key);
        self.charsets.remove(key);
        self.virtual_cols.remove(key);
    }

    /// Configures whether MySQL/MariaDB table and schema names match ASCII-case-insensitively
    /// (`true` when `@@global.lower_case_table_names != 0`, `false` on `0`).
    pub fn set_case_insensitive_tables(&mut self, insensitive: bool) {
        self.case_insensitive_tables = insensitive;
        self.decoder.case_insensitive_tables = insensitive;
        self.targets.set_case_insensitive_tables(insensitive);
    }

    /// Resolves a DDL or binlog `schema.table` name to the canonical key registered in
    /// `self.targets`, preferring any direct table mapping over followed-query-only spellings so
    /// mixed-case direct mappings and followed queries targeting the same physical table under
    /// `lower_case_table_names != 0` always share one canonical metadata/revalidation key.
    fn canonical_target_key(&self, key: &str) -> Option<String> {
        if let Some(direct) = self.targets.table_key(key) {
            return Some(direct.to_owned());
        }
        if !self.targets.is_followed(key) {
            return None;
        }
        self.targets
            .mappings()
            .iter()
            .map(|m| format!("{}.{}", m.schema, m.table))
            .find(|candidate| {
                if self.case_insensitive_tables {
                    candidate.eq_ignore_ascii_case(key)
                } else {
                    candidate == key
                }
            })
            .or_else(|| Some(key.to_owned()))
    }

    /// Marks a table as absent/moved away before streaming begins (for example, after an offline
    /// `RENAME TABLE` cleared a filtered index) so a subsequent startup introspection or
    /// `TABLE_MAP` for a recreated table triggers `READ_AGAIN` and full ownership revalidation,
    /// even if `set_table_metadata` is called in between.
    pub fn mark_gone(&mut self, schema: &str, table: &str) {
        let raw_key = format!("{schema}.{table}");
        let key = self.canonical_target_key(&raw_key).unwrap_or(raw_key);
        self.evict_table_metadata(&key);
        self.gone.insert(key.clone());
        self.needs_revalidation.insert(key);
    }

    /// `true` when `key` (`schema.table`) was marked absent/moved away and must trigger
    /// `READ_AGAIN` if discovered during startup introspection or binlog replay.
    pub(crate) fn needs_revalidation(&self, key: &str) -> bool {
        self.canonical_target_key(key).map_or_else(
            || self.needs_revalidation.contains(key),
            |k| self.needs_revalidation.contains(&k),
        )
    }

    /// The binlog has no rows for what these statements do to a table.
    fn apply_ddl(
        &mut self,
        schema: &str,
        ddl: &Ddl,
        altered: Option<ddl::Name>,
        next_position: u32,
    ) -> io::Result<()> {
        // Before anything is emptied, so that searches keep the old rows until the new ones are read.
        if let Some(key) =
            ddl.replaced.iter().find_map(|n| self.canonical_target_key(&n.key(schema)))
        {
            self.evict_table_metadata(&key);
            self.gone.insert(key.clone());
            self.needs_revalidation.insert(key.clone());
            return Err(read_again(&format!("{key} was replaced")));
        }
        let mut gone: Vec<String> =
            ddl.gone.iter().filter_map(|n| self.canonical_target_key(&n.key(schema))).collect();
        if let Some(db) = &ddl.dropped_database {
            let of_db: Vec<String> = self
                .targets
                .mappings()
                .iter()
                .filter(|m| {
                    m.schema == *db
                        || (self.case_insensitive_tables && m.schema.eq_ignore_ascii_case(db))
                })
                .filter_map(|m| self.canonical_target_key(&format!("{}.{}", m.schema, m.table)))
                .collect();
            for key in of_db {
                if !gone.contains(&key) {
                    gone.push(key);
                }
            }
        }
        let mut cleared = false;
        for key in &gone {
            if self.targets.note_all_of(key) {
                self.evict_table_metadata(key);
                self.gone.insert(key.clone());
                self.needs_revalidation.insert(key.clone());
                return Err(read_again(&format!("{key} was dropped, and a query needs it")));
            }
            let Some((_, engine_idx)) = self.targets.table(key) else { continue };
            self.targets.clear(engine_idx)?;
            self.evict_table_metadata(key);
            self.gone.insert(key.clone());
            self.needs_revalidation.insert(key.clone());
            cleared = true;
        }
        if cleared {
            self.publish_ddl_clear(next_position)?;
        }
        // Any remaining ALTER TABLE / DROP INDEX / CREATE [OR REPLACE] INDEX on a table with a
        // `source.where` predicate (value or `exists`-only) that was not already moved away via
        // `ddl.gone` must re-introspect INFORMATION_SCHEMA and re-read so ownership, column
        // drops/adds/defaults, types, collations, and charsets are revalidated before applying
        // subsequent rows.
        if let Some(key) =
            altered.and_then(|n| self.canonical_target_key(&n.key(schema))).filter(|key| {
                !gone.iter().any(|g| g == key)
                    && self
                        .targets
                        .table(key)
                        .is_some_and(|(reader, _)| reader.row_predicate().is_some())
            })
        {
            self.evict_table_metadata(&key);
            self.gone.insert(key.clone());
            self.needs_revalidation.insert(key.clone());
            return Err(read_again(&format!("{key} was altered")));
        }
        Ok(())
    }

    fn apply_truncate(&mut self, key: &str, next_position: u32) -> io::Result<()> {
        let Some(key) = self.canonical_target_key(key) else {
            return Ok(());
        };
        self.targets.note_all_of(&key);
        let Some((_, engine_idx)) = self.targets.table(&key) else {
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
        let raw_key = format!("{}.{}", tm.schema, tm.table);
        let Some(key) = self.canonical_target_key(&raw_key) else {
            return Ok(());
        };
        // A dropped/recreated or altered filtered table must re-introspect and revalidate
        // ownership via `READ_AGAIN` even when `set_table_metadata` loaded recreated columns or
        // the binlog carries `binlog_row_metadata=FULL` column names.
        if (self.gone.contains(&key) || self.needs_revalidation.contains(&key))
            && self.targets.table(&key).is_some_and(|(reader, _)| reader.row_predicate().is_some())
        {
            return Err(read_again(&format!("{key} was dropped and made again")));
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
        if let Some(pred) = reader.row_predicate() {
            if let Some(vcols) = self.virtual_cols.get(&key) {
                for col in pred.columns() {
                    if vcols.contains(&col.to_ascii_lowercase()) {
                        return Err(unsupported_where_virtual_generated_error(&key, col, true));
                    }
                }
                for col in reader.mapped_columns() {
                    if vcols.contains(&col.to_ascii_lowercase()) {
                        return Err(unsupported_where_virtual_generated_error(&key, col, false));
                    }
                }
            }
            if let (Some(col_names), Some(col_types)) =
                (self.table_columns.get(&key), self.table_types.get(&key))
            {
                let id_col = reader.id_name();
                if let Some((_, (raw_type, _))) =
                    col_names.iter().zip(col_types).find(|(n, _)| n.eq_ignore_ascii_case(id_col))
                {
                    let cs = self
                        .charsets
                        .get(&key)
                        .and_then(|m| m.get(&id_col.to_lowercase()))
                        .map(String::as_str);
                    if let Some(reason) = unsupported_where_id_column(raw_type, cs) {
                        return Err(unsupported_where_id_column_error(
                            &key, id_col, raw_type, reason,
                        ));
                    }
                }
                for (col, (raw_type, _)) in col_names.iter().zip(col_types) {
                    if is_unsupported_binlog_where_type(raw_type) {
                        return Err(unsupported_where_binlog_type_error(&key, col, raw_type));
                    }
                }
                for col in pred.value_columns() {
                    if let Some((_, (raw_type, _))) =
                        col_names.iter().zip(col_types).find(|(n, _)| n.eq_ignore_ascii_case(col))
                    {
                        if let Some(reason) = unsupported_where_column_type(raw_type) {
                            return Err(unsupported_where_column_type_error(
                                &key, col, raw_type, reason,
                            ));
                        }
                    }
                }
            }
            if let Some(charsets) = self.charsets.get(&key) {
                for col in pred.value_columns() {
                    if let Some(cs) = charsets.get(&col.to_lowercase()) {
                        if !is_supported_where_charset(cs) {
                            return Err(unsupported_where_charset_error(&key, col, cs));
                        }
                    }
                }
            }
        }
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
        self.resolved.insert(
            tm.table_id,
            ResolvedTable { label: key, engine_idx, reader: Arc::clone(reader), layout },
        );
        Ok(())
    }

    fn check_row_filter(
        &self,
        table_id: u64,
        row: &[RowValue],
    ) -> Option<(usize, RowFilterStatus)> {
        let t = self.resolved.get(&table_id)?;
        if t.layout.filter_indices().any(|i| matches!(row.get(i), None | Some(RowValue::Omitted))) {
            return Some((t.engine_idx, RowFilterStatus::Incomplete));
        }
        if t.reader.is_excluded(&t.layout, |i| cell(row, i)) {
            Some((t.engine_idx, RowFilterStatus::Excluded))
        } else {
            Some((t.engine_idx, RowFilterStatus::Included))
        }
    }

    fn has_omitted_mapped_column(&self, table_id: u64, row: &[RowValue]) -> bool {
        self.resolved.get(&table_id).is_some_and(|t| {
            t.layout.mapped_indices().any(|i| matches!(row.get(i), None | Some(RowValue::Omitted)))
        })
    }

    fn incomplete_row_image_error(&self, table_id: u64, op: &str) -> io::Error {
        let label = self
            .resolved
            .get(&table_id)
            .map_or_else(|| format!("table_id={table_id}"), |t| t.label.clone());
        read_again(&format!(
            "{label}: MySQL binlog {op} {ROW_IMAGE} (binlog_row_image must be FULL for all writer sessions)"
        ))
    }

    /// Counts a row that cannot become a document, for which this is `None`.
    fn or_skip<T>(&self, table_id: u64, of_row: io::Result<Option<T>>) -> io::Result<Option<T>> {
        of_row.or_else(|e| {
            let Some(t) = self.resolved.get(&table_id) else { return Err(e) };
            // Also of a table whose name came in other letters.
            let Some(m) = self.targets.mappings().get(t.engine_idx) else { return Err(e) };
            m.skipped.skip(&t.label, e).map(|()| None)
        })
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
            row_predicate: None,
            ..TableMapping::default()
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
            skipped: talonsearch_cdc_common::SkippedRows::default(),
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
    fn where_predicate_filters_mysql_binlog_inserts_and_update_transitions() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_where_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title", "tenant_id": "customer"}}"#)
                .unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        // `status` and `published` are NOT in `fields`; `published` arrives as MySQL TINYINT (1/0).
        let pred = RowPredicate::from_json(&serde_json::json!({
            "published": true,
            "status": ["active", "pending"],
            "tenant_id": {"not": 99}
        }))
        .unwrap();
        let map = TableMapping {
            schema: "app".into(),
            table: "items".into(),
            soft_delete_col: None,
            row_predicate: Some(pred),
            ..TableMapping::default()
        };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();

        let cols = ["id", "title", "status", "tenant_id", "published"];
        proc.apply_raw_event(&table_map_frame(50, "app", "items", &cols, 200)).unwrap();

        // INSERT excluded (published=0) and excluded (tenant_id=99) are skipped; matching row indexed.
        proc.apply_raw_event(&write_rows_frame(
            50,
            &[
                encode_row(1, "Draft Item", "active", 7, 0),
                encode_row(2, "Blocked Tenant", "active", 99, 1),
                encode_row(3, "Live Item", "active", 7, 1),
            ],
            320,
        ))
        .unwrap();
        assert!(engine.get_doc(1).unwrap().is_none());
        assert!(engine.get_doc(2).unwrap().is_none());
        assert_eq!(engine.get_doc(3).unwrap().unwrap().title, "Live Item");
        assert_eq!(proc.stats.inserts, 1);

        // UPDATE match -> non-match (published: 1 -> 0) deletes id=3;
        // UPDATE non-match -> match (published: 0 -> 1, status -> pending) upserts id=1.
        proc.apply_raw_event(&update_rows_frame(
            50,
            &[
                (
                    encode_row(3, "Live Item", "active", 7, 1),
                    encode_row(3, "Live Item", "active", 7, 0),
                ),
                (
                    encode_row(1, "Draft Item", "active", 7, 0),
                    encode_row(1, "Published Item", "pending", 7, 1),
                ),
            ],
            480,
        ))
        .unwrap();
        assert!(engine.get_doc(3).unwrap().is_none());
        assert_eq!(engine.get_doc(1).unwrap().unwrap().title, "Published Item");
        assert_eq!(proc.stats.deletes, 1);
        assert_eq!(proc.stats.updates, 1);

        // An excluded -> excluded update sharing id=1 must NOT delete the already-indexed doc 1.
        proc.apply_raw_event(&update_rows_frame(
            50,
            &[(
                encode_row(1, "Draft Variant", "active", 7, 0),
                encode_row(1, "Draft Variant v2", "active", 7, 0),
            )],
            560,
        ))
        .unwrap();
        assert_eq!(engine.get_doc(1).unwrap().unwrap().title, "Published Item");
        assert_eq!(proc.stats.deletes, 1);

        drop((proc, engine));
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
    fn non_utf8_where_value_column_is_rejected_and_charset_alter_triggers_reread() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_charset_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let cols = ["id", "title", "label", "tenant_id", "del"];

        // Non-UTF-8 (`latin1`, `gbk`) value predicate is refused on TABLE_MAP.
        let pred = RowPredicate::from_json(&serde_json::json!({"label": "café"})).unwrap();
        let map = TableMapping {
            schema: "app".into(),
            table: "places".into(),
            soft_delete_col: None,
            row_predicate: Some(pred),
            ..TableMapping::default()
        };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map.clone(), Arc::clone(&engine))], None).unwrap();
        proc.set_charsets("app.places", vec![("label".into(), "latin1".into())]);
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        let err = proc
            .apply_raw_event(&table_map_frame(60, "app", "places", &cols, 200))
            .unwrap_err()
            .to_string();
        assert!(err.contains("latin1") && err.contains("UTF-8 or ASCII"), "{err}");

        // UTF-8 (`utf8mb4`) passes, and any ALTER TABLE or DROP/CREATE INDEX triggers READ_AGAIN
        // for both value and `exists`-only predicates.
        for ddl_sql in [
            "ALTER TABLE places CONVERT TO CHARACTER SET latin1",
            "ALTER TABLE places MODIFY label VARCHAR(32) COLLATE latin1_bin",
            "ALTER TABLE places CHANGE label label BINARY(4)",
            "ALTER TABLE places DROP COLUMN published, ADD COLUMN published TINYINT NOT NULL DEFAULT 0",
            "DROP INDEX idx_places_id ON places",
            "CREATE UNIQUE INDEX idx_places_id ON places (id)",
        ] {
            let mut proc_utf8 =
                MysqlCdcProcessor::new_multi(vec![(map.clone(), Arc::clone(&engine))], None)
                    .unwrap();
            proc_utf8.set_charsets("app.places", vec![("label".into(), "utf8mb4".into())]);
            proc_utf8.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            proc_utf8.apply_raw_event(&fde_crc32_frame()).unwrap();
            proc_utf8.apply_raw_event(&table_map_frame(60, "app", "places", &cols, 200)).unwrap();
            let alter_err = proc_utf8
                .apply_raw_event(&query_frame("app", ddl_sql, 260))
                .unwrap_err()
                .to_string();
            assert!(
                alter_err.contains(READ_AGAIN) && alter_err.contains("was altered"),
                "{ddl_sql}: {alter_err}"
            );
        }

        // DROP TABLE followed by recreating the table with a full-metadata TableMap
        // (`binlog_row_metadata=FULL`) evicts stale UTF-8 metadata and forces READ_AGAIN.
        {
            let mut proc_drop =
                MysqlCdcProcessor::new_multi(vec![(map.clone(), Arc::clone(&engine))], None)
                    .unwrap();
            proc_drop.set_charsets("app.places", vec![("label".into(), "utf8mb4".into())]);
            proc_drop.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            proc_drop.apply_raw_event(&fde_crc32_frame()).unwrap();
            proc_drop.apply_raw_event(&table_map_frame(60, "app", "places", &cols, 200)).unwrap();
            proc_drop.apply_raw_event(&query_frame("app", "DROP TABLE places", 260)).unwrap();
            let recreate_err = proc_drop
                .apply_raw_event(&table_map_frame(61, "app", "places", &cols, 320))
                .unwrap_err()
                .to_string();
            assert!(
                recreate_err.contains(READ_AGAIN)
                    && recreate_err.contains("was dropped and made again"),
                "{recreate_err}"
            );
        }

        // BINARY/VARBINARY/BLOB, ZEROFILL, FLOAT/DOUBLE/REAL, and YEAR value predicates are
        // rejected; exact numeric types and `exists` stay allowed.
        for (col_name, col_type, pred_json, want) in [
            ("label", "binary(4)", serde_json::json!({"label": "AB"}), "binary/blob"),
            ("label", "varbinary(16)", serde_json::json!({"label": "AB"}), "binary/blob"),
            ("label", "blob", serde_json::json!({"label": "AB"}), "binary/blob"),
            (
                "tenant_id",
                "int(5) unsigned zerofill",
                serde_json::json!({"tenant_id": "00007"}),
                "ZEROFILL",
            ),
            ("tenant_id", "float", serde_json::json!({"tenant_id": 1.5}), "floating-point"),
            ("tenant_id", "float(8,2)", serde_json::json!({"tenant_id": 1.5}), "floating-point"),
            ("tenant_id", "double", serde_json::json!({"tenant_id": 1.5}), "floating-point"),
            ("tenant_id", "double(8,2)", serde_json::json!({"tenant_id": 1.5}), "floating-point"),
            ("tenant_id", "real", serde_json::json!({"tenant_id": 1.5}), "floating-point"),
            ("tenant_id", "year", serde_json::json!({"tenant_id": 2026}), "YEAR"),
            ("tenant_id", "year(2)", serde_json::json!({"tenant_id": 26}), "YEAR"),
        ] {
            let bad_map = TableMapping {
                schema: "app".into(),
                table: "places".into(),
                soft_delete_col: None,
                row_predicate: Some(RowPredicate::from_json(&pred_json).unwrap()),
                ..TableMapping::default()
            };
            let mut p =
                MysqlCdcProcessor::new_multi(vec![(bad_map, Arc::clone(&engine))], None).unwrap();
            let types = cols
                .iter()
                .map(|&c| {
                    if c == col_name {
                        col_type.to_owned()
                    } else if c == "id" || c == "tenant_id" {
                        "int".to_owned()
                    } else if c == "del" {
                        "tinyint(1)".to_owned()
                    } else {
                        "varchar(64)".to_owned()
                    }
                })
                .collect();
            p.set_table_metadata(
                "app",
                "places",
                cols.iter().map(|s| (*s).to_owned()).collect(),
                types,
                vec![false; cols.len()],
                vec![None; cols.len()],
            );
            p.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            p.apply_raw_event(&fde_crc32_frame()).unwrap();
            let err = p
                .apply_raw_event(&table_map_frame(60, "app", "places", &cols, 200))
                .unwrap_err()
                .to_string();
            assert!(err.contains(want), "{col_type}: {err}");
        }

        // Exact numeric types and STORED GENERATED columns remain allowed; VIRTUAL GENERATED
        // columns are rejected for BOTH value and `exists`-only predicates.
        assert_eq!(unsupported_where_column_type("int"), None);
        assert_eq!(unsupported_where_column_type("bigint unsigned"), None);
        assert_eq!(unsupported_where_column_type("decimal(12,2)"), None);
        assert_eq!(unsupported_where_column_type("numeric(20,6)"), None);
        assert!(is_virtual_generated_extra("VIRTUAL GENERATED"));
        assert!(!is_virtual_generated_extra("STORED GENERATED"));
        assert!(!is_virtual_generated_extra(""));

        for pred_json in [
            serde_json::json!({"label": "active"}),
            serde_json::json!({"label": {"exists": true}}),
            serde_json::json!({"label": {"exists": false}}),
        ] {
            let vmap = TableMapping {
                schema: "app".into(),
                table: "places".into(),
                soft_delete_col: None,
                row_predicate: Some(RowPredicate::from_json(&pred_json).unwrap()),
                ..TableMapping::default()
            };
            let mut pv =
                MysqlCdcProcessor::new_multi(vec![(vmap, Arc::clone(&engine))], None).unwrap();
            pv.set_virtual_columns("app.places", vec!["label".into()]);
            pv.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            pv.apply_raw_event(&fde_crc32_frame()).unwrap();
            let err = pv
                .apply_raw_event(&table_map_frame(60, "app", "places", &cols, 200))
                .unwrap_err()
                .to_string();
            assert!(err.contains("VIRTUAL GENERATED"), "{pred_json}: {err}");
        }

        // `exists`-only predicates remain allowed on non-UTF-8, BINARY, ZEROFILL, FLOAT/DOUBLE/REAL,
        // and YEAR columns, and ALTER TABLE DROP/ADD still triggers READ_AGAIN for them.
        let exists_map = TableMapping {
            schema: "app".into(),
            table: "places".into(),
            soft_delete_col: None,
            row_predicate: Some(
                RowPredicate::from_json(&serde_json::json!({
                    "label": {"exists": true},
                    "tenant_id": {"exists": true}
                }))
                .unwrap(),
            ),
            ..TableMapping::default()
        };
        for col_type in
            ["int(5) unsigned zerofill", "float", "float(8,2)", "double", "real", "year", "year(2)"]
        {
            let mut proc_exists =
                MysqlCdcProcessor::new_multi(vec![(exists_map.clone(), Arc::clone(&engine))], None)
                    .unwrap();
            proc_exists.set_table_metadata(
                "app",
                "places",
                cols.iter().map(|s| (*s).to_owned()).collect(),
                vec![
                    "int".into(),
                    "varchar(64)".into(),
                    "binary(4)".into(),
                    col_type.into(),
                    "tinyint(1)".into(),
                ],
                vec![false, false, false, false, false],
                vec![None; cols.len()],
            );
            proc_exists.set_charsets("app.places", vec![("label".into(), "latin1".into())]);
            proc_exists.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            proc_exists.apply_raw_event(&fde_crc32_frame()).unwrap();
            proc_exists.apply_raw_event(&table_map_frame(60, "app", "places", &cols, 200)).unwrap();
            let alter_err = proc_exists
                .apply_raw_event(&query_frame(
                    "app",
                    "ALTER TABLE places DROP COLUMN published, ADD COLUMN published TINYINT NOT NULL DEFAULT 0",
                    260,
                ))
                .unwrap_err()
                .to_string();
            assert!(
                alter_err.contains(READ_AGAIN) && alter_err.contains("was altered"),
                "{col_type}: {alter_err}"
            );
        }

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn excluded_row_with_unusable_negative_id_never_stalls_mysql_replication() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_neg_id_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let pred = RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap();
        let map = TableMapping {
            schema: "app".into(),
            table: "items".into(),
            soft_delete_col: None,
            row_predicate: Some(pred),
            ..TableMapping::default()
        };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        let cols = ["id", "title", "status", "tenant_id", "published"];
        proc.apply_raw_event(&table_map_frame(70, "app", "items", &cols, 200)).unwrap();

        // Excluded negative-ID draft can be inserted, updated, and deleted without stalling.
        proc.apply_raw_event(&write_rows_frame(
            70,
            &[encode_row(-1, "Draft", "draft", 1, 0), encode_row(42, "Published", "active", 1, 1)],
            320,
        ))
        .unwrap();
        assert_eq!(engine.get_doc(42).unwrap().unwrap().title, "Published");

        proc.apply_raw_event(&update_rows_frame(
            70,
            &[(encode_row(-1, "Draft", "draft", 1, 0), encode_row(-1, "Draft v2", "draft", 1, 0))],
            440,
        ))
        .unwrap();
        proc.apply_raw_event(&delete_rows_frame(
            70,
            &[encode_row(-1, "Draft v2", "draft", 1, 0)],
            520,
        ))
        .unwrap();
        assert_eq!(engine.get_doc(42).unwrap().unwrap().title, "Published");

        // Transitioning indexed id=42 to an excluded negative ID deletes id=42 cleanly.
        proc.apply_raw_event(&update_rows_frame(
            70,
            &[(
                encode_row(42, "Published", "active", 1, 1),
                encode_row(-1, "Archived", "draft", 1, 0),
            )],
            640,
        ))
        .unwrap();
        assert!(engine.get_doc(42).unwrap().is_none());

        // A matching negative-ID row is left out and counted.
        proc.apply_raw_event(&write_rows_frame(
            70,
            &[encode_row(-1, "Bad Live", "active", 1, 1)],
            720,
        ))
        .unwrap();
        assert_eq!(proc.targets.mappings()[0].skipped.count(), 1);

        drop((proc, engine));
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
            skipped: talonsearch_cdc_common::SkippedRows::default(),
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

    #[test]
    fn renaming_away_filtered_table_clears_index_and_keeps_other_tables_running() {
        for (i, ddl_sql) in ["RENAME TABLE items TO archive", "ALTER TABLE items RENAME TO archive"]
            .into_iter()
            .enumerate()
        {
            let root =
                std::env::temp_dir().join(format!("talon_mysql_rename_{}_{i}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let schema: IndexSchema =
                serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
            let items_engine =
                Arc::new(TalonEngine::create_empty(&root.join("items"), schema.clone()).unwrap());
            let other_engine =
                Arc::new(TalonEngine::create_empty(&root.join("other"), schema).unwrap());
            let items_map = TableMapping {
                schema: "app".into(),
                table: "items".into(),
                soft_delete_col: None,
                row_predicate: Some(
                    RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
                ),
                ..TableMapping::default()
            };
            let other_map = TableMapping {
                schema: "app".into(),
                table: "other".into(),
                soft_delete_col: None,
                row_predicate: None,
                ..TableMapping::default()
            };
            let mut proc = MysqlCdcProcessor::new_multi(
                vec![
                    (items_map, Arc::clone(&items_engine)),
                    (other_map, Arc::clone(&other_engine)),
                ],
                None,
            )
            .unwrap();
            proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            proc.apply_raw_event(&fde_crc32_frame()).unwrap();
            let cols = ["id", "title", "status", "tenant_id", "published"];
            proc.apply_raw_event(&table_map_frame(80, "app", "items", &cols, 200)).unwrap();
            proc.apply_raw_event(&table_map_frame(81, "app", "other", &cols, 240)).unwrap();

            // Seed a matching doc into `items`.
            proc.apply_raw_event(&write_rows_frame(
                80,
                &[encode_row(1, "Keep Me", "active", 1, 1)],
                300,
            ))
            .unwrap();
            assert_eq!(items_engine.get_doc(1).unwrap().unwrap().title, "Keep Me");

            // Renaming `items` away clears its index cleanly without aborting the group.
            proc.apply_raw_event(&query_frame("app", ddl_sql, 360)).unwrap();
            assert!(items_engine.get_doc(1).unwrap().is_none(), "{ddl_sql}");

            // A subsequent insert into another table in the same replication group still applies.
            proc.apply_raw_event(&write_rows_frame(
                81,
                &[encode_row(2, "Other Row", "active", 1, 1)],
                420,
            ))
            .unwrap();
            assert_eq!(other_engine.get_doc(2).unwrap().unwrap().title, "Other Row", "{ddl_sql}");

            drop((proc, items_engine, other_engine));
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn mark_gone_lets_siblings_stream_and_triggers_read_again_on_recreate() {
        let root =
            std::env::temp_dir().join(format!("talon_mysql_mark_gone_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        let items_engine =
            Arc::new(TalonEngine::create_empty(&root.join("items"), schema.clone()).unwrap());
        let other_engine =
            Arc::new(TalonEngine::create_empty(&root.join("other"), schema).unwrap());
        let items_map = TableMapping {
            schema: "app".into(),
            table: "items".into(),
            soft_delete_col: None,
            row_predicate: Some(
                RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
            ),
            ..TableMapping::default()
        };
        let other_map = TableMapping {
            schema: "app".into(),
            table: "other".into(),
            soft_delete_col: None,
            row_predicate: None,
            ..TableMapping::default()
        };
        let mut proc = MysqlCdcProcessor::new_multi(
            vec![(items_map, Arc::clone(&items_engine)), (other_map, Arc::clone(&other_engine))],
            None,
        )
        .unwrap();
        proc.mark_gone("app", "items");
        proc.apply_raw_event(&rotate_frame("mysql-bin.000002", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        let cols = ["id", "title", "status", "tenant_id", "published"];
        proc.apply_raw_event(&table_map_frame(81, "app", "other", &cols, 200)).unwrap();
        proc.apply_raw_event(&write_rows_frame(
            81,
            &[encode_row(2, "Sibling Row", "active", 1, 1)],
            260,
        ))
        .unwrap();
        assert_eq!(other_engine.get_doc(2).unwrap().unwrap().title, "Sibling Row");

        // Recreating `items` MUST still trigger READ_AGAIN even if `set_table_metadata` loaded
        // column metadata for the recreated table (e.g., if recreated without a unique index while
        // a sibling table was filling) and even with FULL binlog metadata.
        proc.set_table_metadata(
            "app",
            "items",
            cols.iter().map(|c| (*c).to_owned()).collect(),
            vec![
                "int".into(),
                "varchar(255)".into(),
                "varchar(32)".into(),
                "int".into(),
                "tinyint(1)".into(),
            ],
            vec![false; 5],
            vec![None; 5],
        );
        assert!(proc.needs_revalidation("app.items"));
        let err =
            proc.apply_raw_event(&table_map_frame(82, "app", "items", &cols, 320)).unwrap_err();
        assert!(err.to_string().contains(READ_AGAIN), "unexpected error: {err}");

        drop((proc, items_engine, other_engine));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fk_mutating_rule_and_version_classifiers() {
        for rule in ["SET NULL", "CASCADE", "SET DEFAULT", "set null", "cascade"] {
            assert!(is_mutating_fk_rule(rule), "expected mutating for {rule}");
        }
        for rule in ["RESTRICT", "NO ACTION", ""] {
            assert!(!is_mutating_fk_rule(rule), "expected safe for {rule}");
        }
        for affected in
            ["8.0.36", "8.4.3", "9.5.0", "10.11.6-MariaDB", "11.4.2-MariaDB-ubu2404", "unknown"]
        {
            assert!(
                mysql_version_omits_fk_binlog_events(affected),
                "expected affected server for {affected}"
            );
        }
        for unaffected in ["9.6.0", "9.6.1-commercial", "10.0.0"] {
            assert!(
                !mysql_version_omits_fk_binlog_events(unaffected),
                "expected MySQL >= 9.6 not affected for {unaffected}"
            );
        }
        let err = unsupported_where_fk_action_error(
            "app.items",
            "`where.parent_id`",
            "fk_parent",
            "ON DELETE SET NULL",
        );
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(err.to_string().contains("ON DELETE SET NULL"));
        assert!(err.to_string().contains("every"));
        let casc = unsupported_where_fk_delete_cascade_error("app.items", "category_id", "fk_cat");
        assert_eq!(casc.kind(), io::ErrorKind::InvalidInput);
        assert!(casc.to_string().contains("ON DELETE CASCADE"));
        assert!(casc.to_string().contains("category_id"));
        assert!(casc.to_string().contains("every"));

        // Shared FK problem detector rejects document-ID, `soft_delete`, and mapped content column
        // mutations on MariaDB / MySQL < 9.6, ignores unrelated unmapped columns, and accepts
        // MySQL >= 9.6.
        let fks = [
            ("id", "fk_parent_pk", "RESTRICT", "CASCADE"),
            ("deleted_at", "fk_soft_delete", "SET NULL", "NO ACTION"),
            ("category_label", "fk_mapped_field", "SET NULL", "NO ACTION"),
            ("unrelated_col", "fk_unrelated", "SET NULL", "CASCADE"),
        ];
        let maria_problems = mysql_where_fk_problems(
            "app.items",
            "id",
            &["published"],
            &["id", "title", "category_label", "deleted_at"],
            "11.4.2-MariaDB",
            fks,
        );
        assert_eq!(maria_problems.len(), 3, "{maria_problems:?}");
        assert!(maria_problems[0].contains("document ID column `id`"), "{}", maria_problems[0]);
        assert!(maria_problems[0].contains("ON UPDATE CASCADE"), "{}", maria_problems[0]);
        assert!(maria_problems[1].contains("mapped column `deleted_at`"), "{}", maria_problems[1]);
        assert!(maria_problems[1].contains("ON DELETE SET NULL"), "{}", maria_problems[1]);
        assert!(
            maria_problems[2].contains("mapped column `category_label`"),
            "{}",
            maria_problems[2]
        );
        assert!(maria_problems[2].contains("ON DELETE SET NULL"), "{}", maria_problems[2]);
        assert!(maria_problems[2].contains("every"), "{}", maria_problems[2]);
        assert_eq!(
            mysql_where_fk_problems(
                "app.items",
                "id",
                &["published"],
                &["id", "title", "category_label", "deleted_at"],
                "9.6.0",
                fks,
            ),
            Vec::<String>::new()
        );

        // MariaDB native `uuid` / `inet4` / `inet6`, `bit`, `vector`, and spatial geometry types
        // encode packed binary bytes in binlog row images while SQL SELECT renders printable text
        // or raw bytes, so reject them for value predicates and live filtered document IDs.
        for bad_col in
            ["uuid", "UUID", "inet4", "inet6", "bit(8)", "vector(3)", "geometry", "point"]
        {
            assert!(
                unsupported_where_column_type(bad_col).is_some(),
                "{bad_col} must be rejected for live value predicates"
            );
            assert!(
                unsupported_where_id_column(bad_col, None).is_some(),
                "{bad_col} must be rejected for live filtered document IDs"
            );
        }
        // `vector(3)` (wire type 242) and MariaDB `COMPRESSED` columns (wire types 140/141) cannot
        // be decoded from binlog row images at all, so live filtered tables containing them must
        // be rejected up front while `enum('compressed','plain')` and `every` polling stay allowed.
        assert!(is_unsupported_binlog_where_type("vector(3)"));
        assert!(is_unsupported_binlog_where_type("VECTOR(1536)"));
        assert!(is_unsupported_binlog_where_type("varchar(255) /*!100301 COMPRESSED*/"));
        assert!(is_unsupported_binlog_where_type("text /*!100301 COMPRESSED*/"));
        assert!(is_unsupported_binlog_where_type("blob compressed"));
        assert!(!is_unsupported_binlog_where_type("varchar(64)"));
        assert!(!is_unsupported_binlog_where_type("enum('compressed','plain')"));
        assert!(!is_unsupported_binlog_where_type("set('compressed','raw')"));
        assert!(unsupported_where_id_column("varchar(64) /*!100301 COMPRESSED*/", Some("utf8mb4"))
            .is_some());

        // `uuid`/`inet4`/`inet6` are printable UTF-8 in SQL SELECT so polled copy stays allowed.
        assert!(unsupported_mysql_lossless_id_column("uuid", None).is_none());
        assert!(unsupported_mysql_lossless_id_column("inet6", None).is_none());
        assert!(unsupported_mysql_lossless_id_column("geometry", None).is_some());

        // Missing-table error classifier accepts ONLY numeric 1146, never MariaDB 1932
        // ("doesn't exist in engine", which also uses SQLSTATE 42S02) or access-denied errors.
        assert!(is_mysql_no_such_table_error(&io::Error::other(
            "MySQL error 1146 (SQLSTATE 42S02): Table 'app.items' doesn't exist"
        )));
        assert!(is_mysql_no_such_table_error(&io::Error::other(
            "MySQL error 1146: Table 'app.items' doesn't exist"
        )));
        for non_missing in [
            "MySQL error 1932 (SQLSTATE 42S02): Table 'app.items' doesn't exist in engine",
            "MySQL error 1142 (SQLSTATE 42000): SELECT command denied to user 'u'@'%' for table 'items'",
            "MySQL error 1044 (SQLSTATE 42000): Access denied for user 'u'@'%' to database 'app'",
            "MySQL error 1143 (SQLSTATE 42000): SELECT command denied for column 'id'",
            "SQLSTATE 42S02 without numeric code",
            "connection reset by peer",
        ] {
            assert!(
                !is_mysql_no_such_table_error(&io::Error::other(non_missing)),
                "must not classify as missing table: {non_missing}"
            );
        }

        // Filtered MySQL tables reject binary/blob/BIT and non-UTF-8/binary-charset document IDs
        // (for both live and copy/poll), PLUS ZEROFILL / FLOAT / DOUBLE / REAL / YEAR for live CDC,
        // while accepting plain integers and UTF-8/ASCII text IDs.
        for (ty, cs) in [
            ("varbinary(16)", None),
            ("binary(16)", None),
            ("blob", None),
            ("tinyblob", None),
            ("bit(8)", None),
            ("varchar(32)", Some("binary")),
            ("varchar(32)", Some("latin1")),
            ("char(16)", None),
        ] {
            assert!(
                unsupported_mysql_lossless_id_column(ty, cs).is_some(),
                "expected lossless ID rejection for {ty} ({cs:?})"
            );
            assert!(
                unsupported_where_id_column(ty, cs).is_some(),
                "expected live ID rejection for {ty} ({cs:?})"
            );
        }
        for (ty, cs) in [
            ("int(5) unsigned zerofill", None),
            ("bigint(20) zerofill", None),
            ("float", None),
            ("double", None),
            ("real", None),
            ("year(4)", None),
        ] {
            assert_eq!(
                unsupported_mysql_lossless_id_column(ty, cs),
                None,
                "live-only formatting mismatch should remain allowed for copy/poll: {ty}"
            );
            assert!(
                unsupported_where_id_column(ty, cs).is_some(),
                "expected live ID rejection for {ty} ({cs:?})"
            );
        }
        for (ty, cs) in [
            ("int", None),
            ("bigint unsigned", None),
            ("varchar(64)", Some("utf8mb4")),
            ("char(36)", Some("ascii")),
            ("varchar(64)", Some("utf8mb3")),
        ] {
            assert_eq!(
                unsupported_where_id_column(ty, cs),
                None,
                "expected valid ID acceptance for {ty} ({cs:?})"
            );
        }
    }

    #[test]
    fn minimal_row_image_delete_removes_doc_and_partial_update_is_refused() {
        use crate::binlog::{EVENT_DELETE_ROWS_V2, EVENT_UPDATE_ROWS_V2};

        let dir =
            std::env::temp_dir().join(format!("talon_mysql_minimal_img_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title", "tenant_id": "customer"}}"#)
                .unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let pred = RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap();
        let map = TableMapping {
            schema: "app".into(),
            table: "items".into(),
            soft_delete_col: None,
            row_predicate: Some(pred),
            ..TableMapping::default()
        };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        let cols = ["id", "title", "status", "tenant_id", "published"];
        proc.apply_raw_event(&table_map_frame(90, "app", "items", &cols, 200)).unwrap();

        // Seed matching docs 1 and 2 via full-image INSERT.
        proc.apply_raw_event(&write_rows_frame(
            90,
            &[encode_row(1, "Keep One", "active", 7, 1), encode_row(2, "Keep Two", "active", 7, 1)],
            320,
        ))
        .unwrap();
        assert_eq!(engine.get_doc(1).unwrap().unwrap().title, "Keep One");
        assert_eq!(engine.get_doc(2).unwrap().unwrap().title, "Keep Two");
        assert_eq!(proc.checkpoint().pos, 320);

        // Build a key-only DELETE_ROWS_V2 for id=1 (`present_bm = 0b00001`: ONLY column 0 `id`
        // is present; `published` is omitted from `present_bm`, NOT SQL NULL).
        let delete_frame = |present_bm: u8, row_bytes: &[u8], next_pos: u32| {
            let mut p = Vec::new();
            p.extend_from_slice(&90u64.to_le_bytes()[..6]);
            p.extend_from_slice(&0u16.to_le_bytes()); // flags
            p.extend_from_slice(&2u16.to_le_bytes()); // extra_data_len = 2 (no extra data)
            p.push(5); // col_count = 5
            p.push(present_bm);
            p.extend_from_slice(row_bytes);
            make_frame(EVENT_DELETE_ROWS_V2, 1_700_000_001, next_pos, &p, true)
        };
        let mut key_only_row = vec![0u8]; // 1-byte null_bm (1 present col, not null)
        key_only_row.extend_from_slice(&1u32.to_le_bytes()); // id = 1
        proc.apply_raw_event(&delete_frame(0b00001, &key_only_row, 400)).unwrap();
        assert!(
            engine.get_doc(1).unwrap().is_none(),
            "key-only DELETE omitting predicate column must delete previously matching doc"
        );
        assert_eq!(proc.stats.deletes, 1);

        // By contrast, a full-image DELETE whose present `published` column is 0 (excluded)
        // skips emitting a delete.
        let excluded_full_row = encode_row(2, "Excluded Row", "active", 7, 0);
        proc.apply_raw_event(&delete_frame(0b11111, &excluded_full_row, 460)).unwrap();
        assert_eq!(
            engine.get_doc(2).unwrap().unwrap().title,
            "Keep Two",
            "full-image DELETE with conclusively excluded predicate column must skip delete"
        );
        assert_eq!(proc.stats.deletes, 1);
        assert_eq!(proc.checkpoint().pos, 460);

        // Helper for partial UPDATE_ROWS_V2 with explicit before/after present bitmaps.
        let partial_update_frame = |bm_before: u8,
                                    bm_after: u8,
                                    before_bytes: &[u8],
                                    after_bytes: &[u8],
                                    next_pos: u32| {
            let mut p = Vec::new();
            p.extend_from_slice(&90u64.to_le_bytes()[..6]);
            p.extend_from_slice(&0u16.to_le_bytes());
            p.extend_from_slice(&2u16.to_le_bytes());
            p.push(5); // col_count
            p.push(bm_before);
            p.push(bm_after);
            p.extend_from_slice(before_bytes);
            p.extend_from_slice(after_bytes);
            make_frame(EVENT_UPDATE_ROWS_V2, 1_700_000_001, next_pos, &p, true)
        };

        // Case (b1): Partial UPDATE omitting `published` in after-image (`bm_after = 0b00011`,
        // only id + title) MUST fail cleanly without advancing checkpoint or mutating doc 2.
        let full_before = encode_row(2, "Keep Two", "active", 7, 1);
        let mut partial_after = vec![0u8]; // 1-byte null_bm (2 present cols)
        partial_after.extend_from_slice(&2u32.to_le_bytes());
        let new_title = b"Partial Title";
        partial_after.push(new_title.len() as u8);
        partial_after.extend_from_slice(new_title);
        let err_after = proc
            .apply_raw_event(&partial_update_frame(
                0b11111,
                0b00011,
                &full_before,
                &partial_after,
                520,
            ))
            .unwrap_err();
        assert_eq!(err_after.kind(), io::ErrorKind::InvalidData);
        assert!(err_after.to_string().contains("binlog_row_image"), "{err_after}");
        assert_eq!(proc.checkpoint().pos, 460, "failed partial UPDATE must not advance checkpoint");
        assert_eq!(engine.get_doc(2).unwrap().unwrap().title, "Keep Two");

        // Case (b2): Partial UPDATE omitting `published` in before-image (`bm_before = 0b00001`,
        // key-only before + full excluded after) MUST fail cleanly rather than treating omitted
        // before-image as excluded and leaving doc 2 stale.
        let mut key_only_before = vec![0u8];
        key_only_before.extend_from_slice(&2u32.to_le_bytes());
        let excluded_after = encode_row(2, "Keep Two", "active", 7, 0);
        let err_before = proc
            .apply_raw_event(&partial_update_frame(
                0b00001,
                0b11111,
                &key_only_before,
                &excluded_after,
                580,
            ))
            .unwrap_err();
        assert_eq!(err_before.kind(), io::ErrorKind::InvalidData);
        assert!(err_before.to_string().contains("binlog_row_image"), "{err_before}");
        assert_eq!(proc.checkpoint().pos, 460, "failed partial UPDATE must not advance checkpoint");
        assert_eq!(engine.get_doc(2).unwrap().unwrap().title, "Keep Two");

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_row_that_cannot_become_a_document_is_left_out() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_bad_row_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema = serde_json::from_str(
            r#"{"fields": {"title": "title", "body": "date", "tenant_id": "filter"}}"#,
        )
        .unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let map =
            TableMapping { schema: "app".into(), table: "items".into(), ..TableMapping::default() };
        let skipped = map.skipped.clone();
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        let cols = ["id", "title", "body", "tenant_id", "del"];
        proc.apply_raw_event(&table_map_frame(90, "app", "items", &cols, 200)).unwrap();
        let has = |id: u64| engine.get_doc(id).unwrap().is_some();
        let row = |id, date: &str| encode_row(id, "Lamp", date, 1, 0);
        let good = "2026-01-02";

        let rows = [row(1, good), row(2, "never"), row(3, good), row(-4, good)];
        proc.apply_raw_event(&write_rows_frame(90, &rows, 300)).unwrap();
        assert_eq!((has(1), has(2), has(3), skipped.count()), (true, false, true, 2));
        // The document of an earlier version goes, also under the ID that the row had.
        let pairs = [(row(1, good), row(1, "never")), (row(3, good), row(-5, good))];
        proc.apply_raw_event(&update_rows_frame(90, &pairs, 400)).unwrap();
        assert_eq!((has(1), has(3), skipped.count()), (false, false, 4));
        // A row comes back once it is put right, and one without a document can be deleted.
        let pairs = [(row(2, "never"), row(2, good)), (row(-5, good), row(3, good))];
        proc.apply_raw_event(&update_rows_frame(90, &pairs, 500)).unwrap();
        proc.apply_raw_event(&delete_rows_frame(90, &[row(-4, good)], 600)).unwrap();
        assert!(has(2) && has(3));

        // A change that lacks `body` does not say that it is empty, so the table is read again.
        let mut p = Vec::new();
        p.extend_from_slice(&90u64.to_le_bytes()[..6]);
        p.extend_from_slice(&[0, 0, 2, 0, 5, 0b11111, 0b00011]);
        p.extend_from_slice(&row(2, good));
        p.extend_from_slice(&[0, 2, 0, 0, 0, 3]);
        p.extend_from_slice(b"Mug");
        let update = make_frame(crate::binlog::EVENT_UPDATE_ROWS_V2, 1_700_000_001, 700, &p, true);
        let err = proc.apply_raw_event(&update).unwrap_err().to_string();
        assert!(err.starts_with(READ_AGAIN) && err.contains(ROW_IMAGE), "{err}");
        assert_eq!(engine.get_doc(2).unwrap().unwrap().title, "Lamp");

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtual_generated_mapped_column_rejected_on_filtered_table() {
        let dir =
            std::env::temp_dir().join(format!("talon_mysql_vgen_mapped_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
        let map = TableMapping {
            schema: "app".into(),
            table: "items".into(),
            soft_delete_col: None,
            row_predicate: Some(
                RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
            ),
            ..TableMapping::default()
        };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();
        proc.set_virtual_columns("app.items", vec!["title".into()]);
        let cols = ["id", "title", "status", "tenant_id", "published"];
        let err =
            proc.apply_raw_event(&table_map_frame(95, "app", "items", &cols, 200)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        let msg = err.to_string();
        assert!(msg.contains("mapped column `title`"), "{msg}");
        assert!(msg.contains("VIRTUAL GENERATED"), "{msg}");
        assert!(msg.contains("STORED GENERATED"), "{msg}");
        assert!(msg.contains("every"), "{msg}");

        drop((proc, engine));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn binary_and_varbinary_doc_id_rejected_on_filtered_table() {
        for (i, id_type) in
            ["varbinary(16)", "binary(16)", "int(5) unsigned zerofill", "bit(8)", "uuid"]
                .into_iter()
                .enumerate()
        {
            let dir =
                std::env::temp_dir().join(format!("talon_mysql_bin_id_{}_{i}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let schema: IndexSchema =
                serde_json::from_str(r#"{"fields": {"id": "text_id", "title": "title"}}"#).unwrap();
            let engine = Arc::new(TalonEngine::create_empty(&dir, schema).unwrap());
            let map = TableMapping {
                schema: "app".into(),
                table: "items".into(),
                soft_delete_col: None,
                row_predicate: Some(
                    RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
                ),
                ..TableMapping::default()
            };
            let mut proc =
                MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&engine))], None).unwrap();
            proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            proc.apply_raw_event(&fde_crc32_frame()).unwrap();
            let cols = ["id", "title", "status", "tenant_id", "published"];
            proc.set_table_metadata(
                "app",
                "items",
                cols.iter().map(|c| (*c).to_owned()).collect(),
                vec![
                    id_type.into(),
                    "varchar(200)".into(),
                    "varchar(200)".into(),
                    "int".into(),
                    "tinyint(1)".into(),
                ],
                vec![false; 5],
                vec![None; 5],
            );
            let err =
                proc.apply_raw_event(&table_map_frame(97, "app", "items", &cols, 200)).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{id_type}: {err}");
            let msg = err.to_string();
            assert!(msg.contains("document ID column `id`"), "{id_type}: {msg}");
            assert!(msg.contains(id_type), "{id_type}: {msg}");

            drop((proc, engine));
            let _ = fs::remove_dir_all(&dir);
        }

        // Both `where: {"embedding": {"exists": true}}` AND an unmapped, non-predicate `vector(3)`
        // or MariaDB `COMPRESSED` column on a live filtered table are rejected up front during
        // TABLE_MAP resolution.
        for (vi, (pred_json, col_type)) in [
            (serde_json::json!({"embedding": {"exists": true}}), "vector(3)"),
            (serde_json::json!({"status": "active"}), "vector(3)"),
            (serde_json::json!({"status": "active"}), "varchar(255) /*!100301 COMPRESSED*/"),
            (serde_json::json!({"status": "active"}), "blob compressed"),
        ]
        .into_iter()
        .enumerate()
        {
            let vec_dir = std::env::temp_dir()
                .join(format!("talon_mysql_vector_where_{}_{vi}", std::process::id()));
            let _ = fs::remove_dir_all(&vec_dir);
            let vec_schema: IndexSchema =
                serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
            let vec_eng = Arc::new(TalonEngine::create_empty(&vec_dir, vec_schema).unwrap());
            let vec_map = TableMapping {
                schema: "app".into(),
                table: "items".into(),
                soft_delete_col: None,
                row_predicate: Some(RowPredicate::from_json(&pred_json).unwrap()),
                ..TableMapping::default()
            };
            let mut vec_proc =
                MysqlCdcProcessor::new_multi(vec![(vec_map, Arc::clone(&vec_eng))], None).unwrap();
            vec_proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            vec_proc.apply_raw_event(&fde_crc32_frame()).unwrap();
            let cols = ["id", "title", "status", "tenant_id", "embedding"];
            vec_proc.set_table_metadata(
                "app",
                "items",
                cols.iter().map(|c| (*c).to_owned()).collect(),
                vec![
                    "int".into(),
                    "varchar(200)".into(),
                    "varchar(200)".into(),
                    "int".into(),
                    col_type.into(),
                ],
                vec![false; 5],
                vec![None; 5],
            );
            let vec_err = vec_proc
                .apply_raw_event(&table_map_frame(98, "app", "items", &cols, 200))
                .unwrap_err();
            assert_eq!(vec_err.kind(), io::ErrorKind::InvalidInput, "{col_type}: {vec_err}");
            let vec_msg = vec_err.to_string();
            assert!(vec_msg.contains("column `embedding`"), "{col_type}: {vec_msg}");
            assert!(vec_msg.contains(col_type), "{col_type}: {vec_msg}");
            assert!(vec_msg.contains("every"), "{col_type}: {vec_msg}");
            drop((vec_proc, vec_eng));
            let _ = fs::remove_dir_all(&vec_dir);
        }
    }

    #[test]
    fn case_insensitive_table_ddl_forces_revalidation_when_enabled() {
        for (i, ddl_sql) in [
            "ALTER TABLE ITEMS DROP INDEX unique_doc_id",
            "ALTER TABLE APP.ITEMS DROP INDEX unique_doc_id",
            "DROP INDEX unique_doc_id ON `APP`.`ITEMS`",
            "CREATE OR REPLACE INDEX unique_doc_id ON `ITEMS` (id)",
        ]
        .into_iter()
        .enumerate()
        {
            let dir =
                std::env::temp_dir().join(format!("talon_mysql_lctn_{}_{i}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            let schema: IndexSchema =
                serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
            let make_proc = |sub: &str, insensitive: bool| {
                let eng =
                    Arc::new(TalonEngine::create_empty(&dir.join(sub), schema.clone()).unwrap());
                let map = TableMapping {
                    schema: "app".into(),
                    table: "items".into(),
                    soft_delete_col: None,
                    row_predicate: Some(
                        RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
                    ),
                    ..TableMapping::default()
                };
                let mut proc =
                    MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&eng))], None).unwrap();
                proc.set_case_insensitive_tables(insensitive);
                proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
                proc.apply_raw_event(&fde_crc32_frame()).unwrap();
                let cols = ["id", "title", "status", "tenant_id", "published"];
                proc.apply_raw_event(&table_map_frame(96, "app", "items", &cols, 200)).unwrap();
                proc.apply_raw_event(&write_rows_frame(
                    96,
                    &[encode_row(1, "Keep Me", "active", 7, 1)],
                    300,
                ))
                .unwrap();
                (proc, eng)
            };

            // When `lower_case_table_names == 0` (`case_insensitive_tables == false`),
            // `ITEMS` / `APP.ITEMS` is a distinct table name and leaves `app.items` untouched.
            let (mut exact_proc, exact_eng) = make_proc("exact", false);
            exact_proc.apply_raw_event(&query_frame("app", ddl_sql, 360)).unwrap();
            assert_eq!(exact_eng.get_doc(1).unwrap().unwrap().title, "Keep Me", "{ddl_sql}");
            assert!(!exact_proc.needs_revalidation("app.items"), "{ddl_sql}");

            // When `lower_case_table_names != 0` (`case_insensitive_tables == true`),
            // `ITEMS` / `APP.ITEMS` matches `app.items` and triggers `READ_AGAIN`.
            let (mut ci_proc, ci_eng) = make_proc("ci", true);
            let err = ci_proc.apply_raw_event(&query_frame("app", ddl_sql, 360)).unwrap_err();
            assert!(err.to_string().contains(READ_AGAIN), "{ddl_sql}: {err}");
            assert!(ci_proc.needs_revalidation("app.items"), "{ddl_sql}");

            drop((exact_proc, exact_eng, ci_proc, ci_eng));
            let _ = fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_followed_column_that_is_left_out_may_change_any_document() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_left_out_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        for (value, is_unread) in
            [(RowValue::Omitted, true), (RowValue::Null, false), (RowValue::Int(7), true)]
        {
            let engine = Arc::new(TalonEngine::create_empty(&dir, schema.clone()).unwrap());
            let mut proc = MysqlCdcProcessor::new_multi(vec![], None).unwrap();
            proc.follow_query(FollowedQuery {
                engine: Arc::clone(&engine),
                query: "SELECT id, title FROM app.items".into(),
                dialect: talonsearch_cdc_common::followed::Dialect::MySql,
                tables: vec![talonsearch_cdc_common::followed::FollowedTable {
                    schema: "app".into(),
                    table: "items".into(),
                    column: "tenant_id".into(),
                }],
                compare: Arc::new(|_| Ok(true)),
                compare_every: Duration::from_secs(3600),
                compare_in: Duration::from_secs(3600),
                skipped: talonsearch_cdc_common::SkippedRows::default(),
            });
            proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
            proc.apply_raw_event(&fde_crc32_frame()).unwrap();
            let cols = ["id", "title", "status", "tenant_id", "published"];
            proc.apply_raw_event(&table_map_frame(101, "app", "items", &cols, 200)).unwrap();
            let mut row = vec![RowValue::Null; cols.len()];
            row[3] = value.clone();
            proc.note_rows(101, [&row].into_iter());
            assert_eq!(proc.targets.is_unread(), is_unread, "{value:?}");
            drop((proc, engine));
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn case_insensitive_direct_mapping_and_followed_query_both_receive_rows_and_revalidate() {
        let dir = std::env::temp_dir().join(format!("talon_mysql_ci_both_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let schema: IndexSchema =
            serde_json::from_str(r#"{"fields": {"title": "title"}}"#).unwrap();
        let direct_eng =
            Arc::new(TalonEngine::create_empty(&dir.join("direct"), schema.clone()).unwrap());
        let query_eng = Arc::new(TalonEngine::create_empty(&dir.join("query"), schema).unwrap());

        // Direct filtered mapping uses `app.Items`, while the followed query depends on
        // lowercase `app.items` (the same physical table when `lower_case_table_names != 0`).
        let map = TableMapping {
            schema: "app".into(),
            table: "Items".into(),
            soft_delete_col: None,
            row_predicate: Some(
                RowPredicate::from_json(&serde_json::json!({"published": true})).unwrap(),
            ),
            ..TableMapping::default()
        };
        let mut proc =
            MysqlCdcProcessor::new_multi(vec![(map, Arc::clone(&direct_eng))], None).unwrap();
        proc.follow_query(FollowedQuery {
            engine: Arc::clone(&query_eng),
            query: "SELECT id, title FROM app.items".into(),
            dialect: talonsearch_cdc_common::followed::Dialect::MySql,
            tables: vec![talonsearch_cdc_common::followed::FollowedTable {
                schema: "app".into(),
                table: "items".into(),
                column: "id".into(),
            }],
            compare: Arc::new(|_| Ok(true)),
            compare_every: Duration::from_secs(3600),
            compare_in: Duration::from_secs(3600),
            skipped: talonsearch_cdc_common::SkippedRows::default(),
        });
        proc.set_case_insensitive_tables(true);
        proc.apply_raw_event(&rotate_frame("mysql-bin.000001", 4, 0)).unwrap();
        proc.apply_raw_event(&fde_crc32_frame()).unwrap();

        let cols = ["id", "title", "status", "tenant_id", "published"];
        // Binlog emits lowercase `app.items`: BOTH the direct `app.Items` index AND the `app.items`
        // followed query must receive the row change!
        proc.apply_raw_event(&table_map_frame(101, "app", "items", &cols, 200)).unwrap();
        proc.apply_raw_event(&write_rows_frame(
            101,
            &[encode_row(42, "Shared Row", "active", 7, 1)],
            300,
        ))
        .unwrap();
        assert_eq!(direct_eng.get_doc(42).unwrap().unwrap().title, "Shared Row");
        assert!(
            proc.targets.is_unread(),
            "followed query on `app.items` must record the changed ID alongside direct `app.Items`"
        );

        // `ALTER TABLE` using EITHER lowercase `items` OR uppercase `Items` must revalidate the
        // direct filtered mapping (`app.Items`).
        for ddl_sql in [
            "ALTER TABLE items DROP INDEX unique_doc_id",
            "ALTER TABLE Items DROP INDEX unique_doc_id",
        ] {
            let err = proc.apply_raw_event(&query_frame("app", ddl_sql, 360)).unwrap_err();
            assert!(err.to_string().contains(READ_AGAIN), "{ddl_sql}: {err}");
            assert!(proc.needs_revalidation("app.Items"), "{ddl_sql}");
            assert!(proc.needs_revalidation("app.items"), "{ddl_sql}");
        }

        drop((proc, direct_eng, query_eng));
        let _ = fs::remove_dir_all(&dir);
    }
}
