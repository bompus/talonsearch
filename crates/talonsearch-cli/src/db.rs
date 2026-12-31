//! Database access behind the config's `source`: reading rows, listing tables, following changes.

use crate::config::{fail, Mode, Source};
use crate::tables::followed_query;
use serde_json::json;
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::hash::BuildHasher as _;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::Duration;
use talonsearch_cdc_common::followed::{inner_query, Gate};
use talonsearch_cdc_common::{write_atomic_file, Column, RowLayout, RowReader, TableMapping};
use talonsearch_core::keyed::KeyedSet;
use talonsearch_core::mapping::xxh64;
use talonsearch_core::{
    now_unix_ms, sync_dir, DocInput, DocMapper, FillThreads, FilterSpec, SyncReport, TalonEngine,
    WriterHealth, WriterHealthState,
};
use talonsearch_mysql_cdc::wire::{self as mysql, MysqlReplConfig, SslMode};
use talonsearch_mysql_cdc::{MysqlCdcProcessor, BINLOG_BEGAN_AGAIN, READ_AGAIN, SCHEMA_DRIFT};
use talonsearch_pg_cdc::pgoutput::{format_lsn, parse_lsn};
use talonsearch_pg_cdc::wire::{self as pg, PgReplConfig, ServerIdentity};
use talonsearch_pg_cdc::{CdcProcessor, READ_AGAIN as PG_READ_AGAIN, START_OVER};

const SYNC_BATCH: usize = 50_000;
/// MySQL error text when the server has deleted the binlog a checkpoint points into.
const MYSQL_BINLOG_GONE: &str = "1236";

pub(crate) type Row = Vec<Option<String>>;

#[derive(Clone)]
pub(crate) enum Database {
    Pg(PgReplConfig),
    Mysql(MysqlReplConfig),
}

const READ_A_VIEW_EVERY: &str = "1m";

/// `talonsearch_shop` for the database `shop`. The name of a slot can only have small letters, digits and
/// `_`, and 63 of them, so any other name of a database gets a number that stands for it.
fn default_slot(database: &str) -> String {
    let is_fine = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_';
    if database.len() <= 51 && database.bytes().all(is_fine) {
        return format!("talonsearch_{database}");
    }
    let plain = |c: char| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' };
    let start: String = database.chars().map(plain).take(42).collect();
    format!("talonsearch_{start}_{:08x}", xxh64(database.as_bytes()) as u32)
}

/// The slot that a standby is followed with, for the `slot` that its primary would be followed with.
fn standby_slot(slot: &str) -> String {
    match slot.get(..46) {
        Some(start) if slot.len() > 55 => {
            format!("{start}_{:08x}_standby", xxh64(slot.as_bytes()) as u32)
        }
        _ => format!("{slot}_standby"),
    }
}

/// A column found by `list_tables`.
#[derive(Debug, Clone)]
pub(crate) struct TableColumn {
    pub name: String,
    pub kind: talonsearch_cdc_common::ColumnKind,
    pub primary_key: bool,
}

pub(crate) fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl Database {
    pub(crate) fn connect_info(url: &str) -> io::Result<Self> {
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            let mut u = pg::parse_pg_url(url)?;
            let user = u.user.take().unwrap_or_else(|| "postgres".to_owned());
            return Ok(Self::Pg(PgReplConfig {
                host: u.host.take().unwrap_or_else(|| "127.0.0.1".to_owned()),
                port: u.port.unwrap_or(5432),
                database: u.database.take().unwrap_or_else(|| user.clone()),
                user,
                password: u.password.take(),
                slot: String::new(),
                publication: String::new(),
                ssl_mode: u.ssl_mode.unwrap_or(SslMode::Prefer),
                ssl_root_cert: u.ssl_root_cert.take(),
                expect_server: None,
                kept: None,
            }));
        }
        if url.starts_with("mysql://") || url.starts_with("mariadb://") {
            let mut u = mysql::parse_mysql_url(url)?;
            return Ok(Self::Mysql(MysqlReplConfig {
                host: u.host.take().unwrap_or_else(|| "127.0.0.1".to_owned()),
                port: u.port.unwrap_or(3306),
                user: u.user.take().unwrap_or_else(|| "root".to_owned()),
                password: u.password.take(),
                database: u.database.take(),
                server_id: 0,
                ssl_mode: u.ssl_mode.unwrap_or(SslMode::Prefer),
                ssl_root_cert: u.ssl_root_cert.take(),
                expect_server: None,
            }));
        }
        Err(fail(
            "the database URL must start with postgres://, postgresql://, mysql:// or mariadb://",
        ))
    }

    fn query(
        &self,
        sql: &str,
        on_row: impl FnMut(&[Column], Row) -> io::Result<()>,
    ) -> io::Result<()> {
        match self {
            Self::Pg(c) => pg::query_rows(c, sql, false, on_row),
            Self::Mysql(c) => mysql::query_rows(c, sql, on_row),
        }
    }

    pub(crate) fn rows(&self, sql: &str) -> io::Result<Vec<Row>> {
        let mut out = Vec::new();
        self.query(sql, |_, r| {
            out.push(r);
            Ok(())
        })?;
        Ok(out)
    }

    /// For questions that follow each other at once: over one session, which ends with this. MySQL has a new
    /// one for each, which costs little.
    fn with_kept_session(&self) -> Self {
        match self {
            Self::Pg(cfg) => {
                let mut next = cfg.clone();
                next.kept = Some(Arc::default());
                Self::Pg(next)
            }
            Self::Mysql(cfg) => Self::Mysql(cfg.clone()),
        }
    }

    /// Runs a statement that changes the database's replication setup.
    fn setup(&self, sql: &str) -> io::Result<()> {
        match self {
            Self::Pg(c) => pg::query_rows(c, sql, true, |_, _| Ok(())),
            Self::Mysql(_) => Err(fail("MySQL needs no setup statements")),
        }
    }

    /// Identifies the server and database, without credentials.
    pub(crate) fn identity(&self) -> String {
        match self {
            Self::Pg(c) => format!("pg://{}:{}/{}", c.host, c.port, c.database),
            Self::Mysql(c) => {
                format!("mysql://{}:{}/{}", c.host, c.port, c.database.as_deref().unwrap_or(""))
            }
        }
    }

    /// Names the rows that a login gets from a source. A new password does not change it. A new
    /// address does, because another server can have a table and login of the same names.
    pub(crate) fn rows_id(&self, src: &Source) -> String {
        let user = match self {
            Self::Pg(c) => &c.user,
            Self::Mysql(c) => &c.user,
        };
        let rows = json!([self.identity(), user, src.table, src.query, src.soft_delete]);
        format!("{:016x}", xxh64(rows.to_string().as_bytes()))
    }

    /// The publication a source is followed through. Only PostgreSQL has them.
    pub(crate) fn publication<'a>(&self, src: &'a Source) -> &'a str {
        match self {
            Self::Pg(_) => src.publication.as_deref().unwrap_or("talonsearch"),
            Self::Mysql(_) => "",
        }
    }

    /// The replication slot of a source. A slot belongs to one database of the server, but its name is that
    /// of the whole server, so the default has the name of the database in it. With MySQL, which has no
    /// slots, sources of one name share a connection.
    fn slot(&self, src: &Source) -> String {
        match (&src.slot, self) {
            (Some(slot), _) => slot.clone(),
            (None, Self::Pg(c)) => default_slot(&c.database),
            (None, Self::Mysql(_)) => "talonsearch".to_owned(),
        }
    }

    /// Why the slot of a source cannot be used for it, if something else on the server has that name.
    pub(crate) fn wrong_slot(&self, src: &Source) -> io::Result<Option<String>> {
        let Self::Pg(c) = self else { return Ok(None) };
        let slot = if c.slot.is_empty() { self.slot(src) } else { c.slot.clone() };
        let found = self.rows(&format!(
            "SELECT database, plugin, database IS NOT DISTINCT FROM current_database() FROM pg_replication_slots WHERE slot_name = {}",
            quote_literal(&slot)
        ))?;
        let Some(row) = found.first() else { return Ok(None) };
        let cell = |i: usize| row.get(i).and_then(|v| v.as_deref());
        let taken = match (cell(0), cell(1)) {
            (Some(_), Some("pgoutput")) if cell(2) == Some("t") => return Ok(None),
            (Some(other), _) if cell(2) != Some("t") => {
                format!("belongs to the database `{other}`, and a slot is for one database only")
            }
            (_, Some(plugin)) => {
                format!("was made for another program, with the plugin `{plugin}`")
            }
            _ => "belongs to a standby of the server".to_owned(),
        };
        let own = default_slot(&c.database);
        let fix = if slot == own {
            "set `slot` in the source to a name that the server does not have yet, such as `search`"
                .to_owned()
        } else {
            format!("remove `slot` from the source, which then uses `{own}`, or set it to a name that the server does not have yet")
        };
        Ok(Some(format!("the replication slot `{slot}` {taken}; {fix}")))
    }

    /// Splits `schema.table`, filling in the connection's default schema.
    pub(crate) fn table_parts(&self, table: &str) -> io::Result<(String, String)> {
        if let Some((s, t)) = table.split_once('.') {
            return Ok((s.to_owned(), t.to_owned()));
        }
        let schema = match self {
            Self::Pg(_) => "public".to_owned(),
            Self::Mysql(c) => c.database.clone().ok_or_else(|| {
                fail("name a database in the URL (mysql://host/db) or write the table as db.table")
            })?,
        };
        Ok((schema, table.to_owned()))
    }

    pub(crate) fn quote(&self, name: &str) -> String {
        match self {
            Self::Pg(_) => pg::quote_pg_ident(name),
            Self::Mysql(_) => mysql::quote_mysql_ident(name),
        }
    }

    /// Whether the name in `table` is that of a view, which may return an ID more than once, as a query may.
    pub(crate) fn is_view(&self, schema: &str, table: &str) -> io::Result<bool> {
        let (schema, table) = (quote_literal(schema), quote_literal(table));
        let views = match self {
            Self::Pg(_) => format!(
                "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {schema} AND c.relname = {table} AND c.relkind IN ('v', 'm')"
            ),
            Self::Mysql(_) => format!(
                "SELECT 1 FROM INFORMATION_SCHEMA.VIEWS \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {table}"
            ),
        };
        Ok(!self.rows(&views)?.is_empty())
    }

    /// A source as `serve` reads it. A database sends no changes under the name of a view, so a view that is
    /// not followed table by table is read on a timer.
    pub(crate) fn with_timer(&self, src: &Source) -> io::Result<Source> {
        let mut src = src.clone();
        if let (None, None, Some(name)) = (&src.every, &src.follow, &src.table) {
            let (schema, table) = self.table_parts(name)?;
            if self.is_view(&schema, &table)? {
                src.every = Some(READ_A_VIEW_EVERY.to_owned());
            }
        }
        Ok(src)
    }

    /// The query of a source with `follow`, as it goes inside another one.
    pub(crate) fn query_of(&self, src: &Source) -> io::Result<String> {
        let Some(view) = &src.table else {
            let query = src.query.as_deref().unwrap_or_default();
            return Ok(inner_query(query, self.dialect()).to_owned());
        };
        let (schema, table) = self.table_parts(view)?;
        Ok(format!("SELECT * FROM {}.{}", self.quote(&schema), self.quote(&table)))
    }

    /// Reads documents from a source, stopping after `limit` when given. A query or a view is read to its
    /// end, and fails when it returns an ID again, as a join does without `GROUP BY`: only one of the rows
    /// could be kept.
    pub(crate) fn read_docs(
        &self,
        src: &Source,
        mapper: &Arc<DocMapper>,
        mut limit: Option<usize>,
        mut on_doc: impl FnMut(DocInput) -> io::Result<()>,
    ) -> io::Result<()> {
        let reader = RowReader::for_index(mapper, src.soft_delete.clone());
        let ignore_case = matches!(self, Self::Mysql(_));
        let label = src.describe();
        let has_unique_ids = match (&src.query, &src.table) {
            (None, Some(t)) => {
                let (schema, table) = self.table_parts(t)?;
                !self.is_view(&schema, &table)?
            }
            _ => false,
        };
        if !has_unique_ids {
            limit = None;
        }
        let sql = match (&src.query, &src.table) {
            (Some(q), _) => inner_query(q, self.dialect()).to_owned(),
            (None, Some(t)) => {
                let (schema, table) = self.table_parts(t)?;
                let from = format!("{}.{}", self.quote(&schema), self.quote(&table));
                // One row reveals the columns, so large ones nobody asked for are never read.
                let mut have: Vec<Column> = Vec::new();
                self.query(&format!("SELECT * FROM {from} LIMIT 1"), |cols, _| {
                    have = cols.to_vec();
                    Ok(())
                })?;
                if have.is_empty() {
                    return Ok(());
                }
                let cols: Vec<String> = reader
                    .select_list(&label, &have, ignore_case)?
                    .iter()
                    .map(|c| self.quote(&c.name))
                    .collect();
                let tail = limit.map_or_else(String::new, |n| format!(" LIMIT {n}"));
                format!("SELECT {} FROM {from}{tail}", cols.join(", "))
            }
            (None, None) => return Err(fail("source needs `table` or `query`")),
        };
        let mut layout: Option<RowLayout> = None;
        let mut ids: KeyedSet<u64> = KeyedSet::default();
        let mut seen = 0usize;
        let mut enough = false;
        let res = self.query(&sql, |cols, row| {
            if limit.is_some_and(|n| seen >= n) {
                enough = true;
                return Err(io::Error::other("enough rows"));
            }
            seen += 1;
            let layout = match &layout {
                Some(l) => l,
                None => layout.insert(reader.layout(&label, cols, ignore_case)?),
            };
            let cell = |i: usize| row.get(i).and_then(|v| v.as_deref()).map(Cow::Borrowed);
            if reader.is_deleted(layout, cell) {
                return Ok(());
            }
            let doc = reader.read_doc(layout, cell)?;
            if !has_unique_ids && !ids.insert(doc.id) {
                let id = talonsearch_core::DocRef::for_log(doc.id, &doc.key);
                return Err(fail(format!(
                    "{label} returns {id} more than once, and an index keeps one row for each; put the rows of an ID together, as with GROUP BY and {}",
                    if ignore_case { "GROUP_CONCAT" } else { "string_agg" }
                )));
            }
            on_doc(doc)
        });
        if enough {
            Ok(())
        } else {
            res
        }
    }

    /// Lists tables with their columns, as `(schema, table) -> columns`.
    pub(crate) fn list_tables(&self) -> io::Result<BTreeMap<(String, String), Vec<TableColumn>>> {
        let sql = match self {
            Self::Pg(_) => {
                "SELECT n.nspname, c.relname, a.attname, a.atttypid::int8, COALESCE(a.attnum = ANY(i.indkey), false) \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                 LEFT JOIN pg_index i ON i.indrelid = c.oid AND i.indisprimary \
                 WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition \
                 AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%' \
                 ORDER BY 1, 2, a.attnum"
            }
            Self::Mysql(_) => {
                "SELECT c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME, c.COLUMN_TYPE, c.COLUMN_KEY = 'PRI' \
                 FROM INFORMATION_SCHEMA.COLUMNS c JOIN INFORMATION_SCHEMA.TABLES t \
                 ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                 WHERE c.TABLE_SCHEMA = DATABASE() AND t.TABLE_TYPE = 'BASE TABLE' \
                 ORDER BY 1, 2, c.ORDINAL_POSITION"
            }
        };
        let mut out: BTreeMap<(String, String), Vec<TableColumn>> = BTreeMap::new();
        for row in self.rows(sql)? {
            let mut it = row.into_iter().map(Option::unwrap_or_default);
            let (Some(schema), Some(table), Some(name), Some(ty), Some(pk)) =
                (it.next(), it.next(), it.next(), it.next(), it.next())
            else {
                continue;
            };
            let kind = match self {
                Self::Pg(_) => talonsearch_pg_cdc::pg_kind(ty.parse().unwrap_or(0)),
                Self::Mysql(_) => talonsearch_mysql_cdc::mysql_kind_by_name(&ty),
            };
            let primary_key = matches!(pk.as_str(), "t" | "1");
            out.entry((schema, table)).or_default().push(TableColumn { name, kind, primary_key });
        }
        Ok(out)
    }
}

/// Makes an index match its source and returns what changed.
pub(crate) fn sync_index(
    db: &Database,
    src: &Source,
    eng: &TalonEngine,
    allow_empty: bool,
) -> io::Result<SyncReport> {
    let read = |on_doc: &mut OnDoc<'_>| db.read_docs(src, eng.mapper(), None, on_doc);
    sync_rows(eng, &db.rows_id(src), allow_empty, &Gate::default(), read)
}

pub(crate) type OnDoc<'a> = dyn FnMut(DocInput) -> io::Result<()> + 'a;

/// The same with the documents of `read`, from the source `rows`, for as long as the gate is open.
pub(crate) fn sync_rows(
    eng: &TalonEngine,
    rows: &str,
    allow_empty: bool,
    gate: &Gate,
    read: impl FnOnce(&mut OnDoc<'_>) -> io::Result<()>,
) -> io::Result<SyncReport> {
    let id = gate.pass(|| {
        // The first fill has nothing to protect, so it writes as it reads. Later ones wait until the
        // whole source has been read, so a failure leaves the last good copy in place.
        let id = if !eng.is_complete(rows) && is_empty(eng) {
            eng.sync_begin(FilterSpec::default())?
        } else {
            eng.sync_begin_held(FilterSpec::default())?
        };
        // If this one stops halfway, the index may hold rows of two sources.
        eng.write_from(rows);
        Ok(id)
    })?;
    let run = || {
        let mut threads = FillThreads::default();
        let mut batch: Vec<DocInput> = Vec::new();
        read(&mut |d| {
            batch.push(d);
            if batch.len() >= SYNC_BATCH {
                let batch = std::mem::take(&mut batch);
                gate.pass(|| threads.run(|| eng.sync_put(&id, batch)))?;
            }
            Ok(())
        })?;
        gate.pass(|| {
            threads.run(|| {
                eng.sync_put(&id, batch)?;
                let report = eng.sync_commit(&id, allow_empty)?;
                eng.mark_complete(rows)?;
                Ok(report)
            })
        })
    };
    // Does nothing to a newer one.
    run().inspect_err(|_| {
        let _ = eng.sync_abort(&id);
    })
}

/// One index kept in step with one table, or with a query that follows several.
#[derive(Clone)]
pub(crate) struct LiveIndex {
    pub name: String,
    pub source: Source,
    /// Set before anything follows the source.
    pub engine: Arc<OnceLock<Arc<TalonEngine>>>,
    /// `Database::rows_id` of the source.
    pub rows_id: String,
    /// `Database::publication` of the source.
    pub publication: String,
    /// Set while the index may lag its database (stream unavailable OR comparison failed).
    pub stale: Arc<AtomicBool>,
    /// Set while the replication stream or timer sync is unavailable.
    pub stream_stale: Arc<AtomicBool>,
    /// Set while a followed-query comparison has failed and not yet recovered.
    pub comparison_stale: Arc<AtomicBool>,
}

impl LiveIndex {
    pub(crate) fn engine(&self) -> io::Result<&Arc<TalonEngine>> {
        let missing = || io::Error::other(format!("index `{}` is not open", self.name));
        self.engine.get().ok_or_else(missing)
    }

    fn sync_stale_flag(&self) {
        let is_stale = self.stream_stale.load(Ordering::Relaxed)
            || self.comparison_stale.load(Ordering::Relaxed);
        self.stale.store(is_stale, Ordering::Relaxed);
    }

    /// Clears a rejected replication cursor (`source_lsn = 0`) when replication history is invalidated.
    pub(crate) fn invalidate_cursor(&self) {
        let Ok(eng) = self.engine() else { return };
        let now = now_unix_ms();
        eng.update_writer_health(|prev| WriterHealth {
            state: prev.state,
            heartbeat_ms: now,
            last_sync_ms: prev.last_sync_ms,
            source_lsn: 0,
        });
    }

    /// Publishes `Filling` into `state.shm` under the writer mutex, clearing any rejected
    /// replication cursor (`source_lsn = 0`) while preserving `last_sync_ms`.
    pub(crate) fn publish_filling(&self) {
        let Ok(eng) = self.engine() else { return };
        let now = now_unix_ms();
        eng.update_writer_health(|prev| WriterHealth {
            state: WriterHealthState::Filling,
            heartbeat_ms: now,
            last_sync_ms: prev.last_sync_ms,
            source_lsn: 0,
        });
    }

    /// Records a completed full fill, clearing any sticky comparison failure and advancing
    /// `last_sync_ms` while keeping `source_lsn = 0` until the new stream establishes its cursor.
    pub(crate) fn finish_fill(&self) {
        self.comparison_stale.store(false, Ordering::Relaxed);
        self.sync_stale_flag();
        let Ok(eng) = self.engine() else { return };
        eng.clear_comparison_stale();
        let now = now_unix_ms();
        eng.update_writer_health(|prev| WriterHealth {
            state: prev.state,
            heartbeat_ms: now,
            last_sync_ms: now,
            source_lsn: 0,
        });
    }

    /// Records CDC stream loss without overwriting `last_sync_ms` or `source_lsn`.
    pub(crate) fn publish_stream_stale(&self) {
        self.stream_stale.store(true, Ordering::Relaxed);
        self.sync_stale_flag();
        let Ok(eng) = self.engine() else { return };
        let fallback =
            if has_copy(self) { WriterHealthState::Stale } else { WriterHealthState::Filling };
        eng.record_stream_health(false, fallback, now_unix_ms(), false, None);
    }

    /// Marks the CDC stream available while keeping `stale` set if a comparison failure is still active.
    pub(crate) fn mark_stream_ready(&self) {
        self.stream_stale.store(false, Ordering::Relaxed);
        self.sync_stale_flag();
    }

    /// Records a followed-query comparison outcome atomically under the writer mutex.
    pub(crate) fn publish_comparison_health(&self, ok: bool) {
        self.comparison_stale.store(!ok, Ordering::Relaxed);
        self.sync_stale_flag();
        let Ok(eng) = self.engine() else { return };
        eng.record_comparison_health(ok, now_unix_ms());
    }

    /// Publishes timer-polled source health under the writer mutex, always setting `source_lsn = 0`.
    pub(crate) fn publish_timer_health(&self, state: WriterHealthState, sync_completed: bool) {
        let is_stale = state != WriterHealthState::Ready;
        self.stream_stale.store(is_stale, Ordering::Relaxed);
        self.sync_stale_flag();
        let Ok(eng) = self.engine() else { return };
        let now = now_unix_ms();
        eng.update_writer_health(|prev| WriterHealth {
            state,
            heartbeat_ms: now,
            last_sync_ms: if sync_completed { now } else { prev.last_sync_ms },
            source_lsn: 0,
        });
    }
}

fn table_entry(db: &Database, l: &LiveIndex) -> io::Result<(TableMapping, Arc<TalonEngine>)> {
    let (schema, table) = db.table_parts(l.source.table.as_deref().unwrap_or_default())?;
    let m = TableMapping { schema, table, soft_delete_col: l.source.soft_delete.clone() };
    Ok((m, Arc::clone(l.engine()?)))
}

/// This file beside an index names its source and the group whose saved position in the database it is
/// up to, and with PostgreSQL the OID of the table. Without it, or with others, the table must be read
/// before changes are followed.
pub(crate) fn fill_file(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join(format!(".{name}.fill"))
}

/// Marker prefix identifying a `.{name}.compare-stale` file created by TalonSearch.
const COMPARE_STALE_HEADER: &str = "talonsearch-compare-stale-v1\n";

/// Persists an unresolved followed-query comparison failure across `serve` restarts for the same source.
pub(crate) fn compare_stale_file(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join(format!(".{name}.compare-stale"))
}

/// Whether an index has a file with the name of `compare_stale_file`, and whether TalonSearch owns it.
enum CompareStaleFile {
    None,
    Ours(String),
    Foreign,
}

fn look_at_compare_stale_file(data_dir: &Path, name: &str) -> io::Result<CompareStaleFile> {
    let path = compare_stale_file(data_dir, name);
    let meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(CompareStaleFile::None),
        Err(e) => return Err(e),
        Ok(m) => m,
    };
    if !meta.file_type().is_file() || meta.len() > 1024 {
        return Ok(CompareStaleFile::Foreign);
    }
    let bytes = fs::read(&path)?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(CompareStaleFile::Foreign);
    };
    let Some(rows_id) = text.strip_prefix(COMPARE_STALE_HEADER).and_then(|s| s.strip_suffix('\n'))
    else {
        return Ok(CompareStaleFile::Foreign);
    };
    if rows_id.is_empty() || rows_id.contains(['\n', '\r']) {
        return Ok(CompareStaleFile::Foreign);
    }
    Ok(CompareStaleFile::Ours(rows_id.to_owned()))
}

/// Returns whether a prior followed-query comparison failed for `rows_id` and has not yet succeeded.
pub(crate) fn has_comparison_stale(data_dir: &Path, name: &str, rows_id: &str) -> bool {
    matches!(look_at_compare_stale_file(data_dir, name), Ok(CompareStaleFile::Ours(saved)) if saved == rows_id)
}

/// Records an unresolved followed-query comparison failure for `rows_id`.
/// Refuses to overwrite a foreign file or symlink at the marker path.
pub(crate) fn mark_comparison_stale_file(
    data_dir: &Path,
    name: &str,
    rows_id: &str,
) -> io::Result<()> {
    let path = compare_stale_file(data_dir, name);
    if matches!(look_at_compare_stale_file(data_dir, name)?, CompareStaleFile::Foreign) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to overwrite foreign file at {}", path.display()),
        ));
    }
    let body = format!("{COMPARE_STALE_HEADER}{rows_id}\n");
    write_atomic_file(&path, body.as_bytes())
}

/// Clears any persisted followed-query comparison failure marker owned by TalonSearch.
/// Foreign files and symlinks at the marker path are left untouched.
pub(crate) fn clear_comparison_stale_file(data_dir: &Path, name: &str) -> io::Result<()> {
    match look_at_compare_stale_file(data_dir, name)? {
        CompareStaleFile::Ours(_) => {
            fs::remove_file(compare_stale_file(data_dir, name))?;
            sync_dir(data_dir)
        }
        CompareStaleFile::None | CompareStaleFile::Foreign => Ok(()),
    }
}

/// Whether an index has a file with the name of `fill_file`, and whether that is one.
enum FillFile {
    None,
    Ours,
    Foreign,
}

fn look_at_fill_file(data_dir: &Path, name: &str) -> io::Result<FillFile> {
    let path = fill_file(data_dir, name);
    if path.is_dir() {
        return Ok(FillFile::Foreign);
    }
    match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(FillFile::None),
        Ok(file) if file == UNFINISHED || is_position(&file) => Ok(FillFile::Ours),
        r => r.map(|_| FillFile::Foreign),
    }
}

/// Before the index misses changes: when an older copy is put in place, or when others of its group are
/// followed without it.
pub(crate) fn forget_position(data_dir: &Path, name: &str) -> io::Result<()> {
    let _ = clear_comparison_stale_file(data_dir, name);
    match look_at_fill_file(data_dir, name)? {
        FillFile::Ours => {
            fs::remove_file(fill_file(data_dir, name))?;
            sync_dir(data_dir)
        }
        // It may be gone only since a call whose sync failed.
        FillFile::None if data_dir.exists() => sync_dir(data_dir),
        FillFile::None | FillFile::Foreign => Ok(()),
    }
}

/// Forgets the position of every index in the directory that is not followed now, or not in the same
/// way, before any group moves on without it.
pub(crate) fn forget_old_positions(
    data_dir: &Path,
    live: &BTreeMap<String, Vec<LiveIndex>>,
) -> io::Result<()> {
    let now = |name: &str| {
        let mut all = live.iter().flat_map(|(group, l)| l.iter().map(move |l| (group, l)));
        all.find(|(_, l)| l.name == name).map(|(group, l)| position(group, l))
    };
    for e in fs::read_dir(data_dir)? {
        let e = e?;
        let file = e.file_name();
        let name = file.to_str().and_then(|f| f.strip_prefix('.')?.strip_suffix(".fill"));
        let Some(name) = name.filter(|n| talonsearchd::is_valid_index_name(n)) else { continue };
        let meta = e.metadata()?;
        if !meta.is_file() || !(POSITION_LEN..=POSITION_LEN + 11).contains(&meta.len()) {
            continue;
        }
        let had = fs::read(e.path())
            .map_err(|err| io::Error::new(err.kind(), format!("{}: {err}", e.path().display())))?;
        if is_position(&had) && now(name).is_none_or(|p| !had.starts_with(p.as_bytes())) {
            forget_position(data_dir, name)?;
        }
    }
    Ok(())
}

/// PostgreSQL leaves out the changes from before a table was in the publication that is asked for.
fn position(group: &str, l: &LiveIndex) -> String {
    // Another table in `follow` may have changed since.
    let follow = l.source.follow.as_ref().map_or(String::new(), |f| format!("#{}", json!(f)));
    let way = format!("{group}#{}{follow}", l.publication);
    format!("{} {:016x}", l.rows_id, xxh64(way.as_bytes()))
}

/// Without the OID, which follows after a space.
const POSITION_LEN: u64 = 33;
/// In place of a position while a table is read.
const UNFINISHED: &[u8] = b"unfinished";

/// Whether a file holds what `position` returns. Someone else's file may have such a name too.
fn is_position(file: &[u8]) -> bool {
    let Some((position, oid)) = file.split_at_checked(POSITION_LEN as usize) else {
        return false;
    };
    let is_position = position.iter().enumerate().all(|(i, b)| match i {
        16 => *b == b' ',
        _ => b.is_ascii_hexdigit(),
    });
    is_position && (oid.is_empty() || saved_oid(file).is_some())
}

/// The OID in the contents of a `fill_file`.
fn saved_oid(file: &[u8]) -> Option<u32> {
    std::str::from_utf8(file.get(POSITION_LEN as usize..)?).ok()?.strip_prefix(' ')?.parse().ok()
}

fn needs_fill(data_dir: &Path, group: &str, l: &LiveIndex, oid: Option<u32>) -> bool {
    // An empty one costs nothing to read again, and may be a copy from before the saved position.
    l.engine().is_ok_and(|engine| is_empty(engine))
        || !has_copy(l)
        || !is_up_to_date(data_dir, group, l, oid)
}

/// Whether an index is up to the saved position of its group, by its file.
fn is_up_to_date(data_dir: &Path, group: &str, l: &LiveIndex, oid: Option<u32>) -> bool {
    fs::read(fill_file(data_dir, &l.name)).is_ok_and(|p| {
        p.starts_with(position(group, l).as_bytes())
            // One without it is from before this was saved.
            && saved_oid(&p).is_none_or(|saved| Some(saved) == oid)
    })
}

fn key_of(group: &str) -> String {
    format!("{:016x}", xxh64(group.as_bytes()))
}

/// The position of a group in PostgreSQL. Named after the server too, since databases on several servers can
/// have the same name.
fn position_file(data_dir: &Path, group: &str) -> PathBuf {
    data_dir.join(format!(".pg-{}.checkpoint", key_of(group)))
}

/// Has a group start over: without a position, `serve` reads all its tables again and makes a new slot.
/// PostgreSQL would send older changes again over what a table has now, and nothing of what was left out.
pub(crate) fn forget_group(data_dir: &Path, group: &str) -> io::Result<()> {
    match fs::remove_file(position_file(data_dir, group)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        done => done.and_then(|()| sync_dir(data_dir)),
    }
}

/// Whether the index can answer searches, if perhaps with old results.
pub(crate) fn has_copy(l: &LiveIndex) -> bool {
    l.engine().is_ok_and(|engine| engine.is_complete(&l.rows_id))
}

/// Says that an index is up to the saved position of its group.
pub(crate) fn save_position(
    data_dir: &Path,
    group: &str,
    l: &LiveIndex,
    oid: Option<u32>,
) -> io::Result<()> {
    let oid = oid.map_or(String::new(), |oid| format!(" {oid}"));
    let (file, text) = (fill_file(data_dir, &l.name), position(group, l) + &oid);
    if l.source.follow.is_none() && fs::read(&file).is_ok_and(|had| had == text.as_bytes()) {
        return Ok(());
    }
    write_atomic_file(&file, text.as_bytes())
}

/// `oid` is from before the rows are read, so that a table that is replaced meanwhile is read again.
fn fill(
    db: &Database,
    group: &str,
    l: &LiveIndex,
    data_dir: &Path,
    oid: Option<u32>,
) -> io::Result<()> {
    let state = fill_file(data_dir, &l.name);
    if matches!(look_at_fill_file(data_dir, &l.name)?, FillFile::Foreign) {
        return Err(fail(format!(
            "{} is needed for index `{}`, but it has something else; move it to another place",
            state.display(),
            l.name
        )));
    }
    write_atomic_file(&state, UNFINISHED)?;
    l.publish_filling();
    // An index that has held its whole table also follows it to empty.
    let r = sync_index(db, &l.source, l.engine()?, has_copy(l))
        .map_err(|e| io::Error::new(e.kind(), format!("index `{}`: {e}", l.name)))?;
    talonsearch_core::log!(
        "talonsearch: `{}` filled from {}: {} written, {} unchanged, {} deleted",
        l.name,
        l.source.describe(),
        r.written,
        r.unchanged,
        r.deleted
    );
    save_position(data_dir, group, l, oid)?;
    let _ = clear_comparison_stale_file(data_dir, &l.name);
    l.finish_fill();
    Ok(())
}

fn is_empty(e: &TalonEngine) -> bool {
    e.meta().doc_count == 0 && e.l0_len() == 0
}

/// Whether to wait after an error. Not for an index without a copy to answer from, unless this
/// `waits_to_fill`.
fn can_wait(url: &str, live: &[LiveIndex], waits_to_fill: bool, e: &io::Error) -> bool {
    let is_gone = Database::connect_info(url).is_ok_and(|db| db.is_retryable(e));
    if live.iter().all(has_copy) {
        // Answers go on until someone changes the settings of the database.
        is_gone || pg::is_own_standby(e)
    } else {
        is_gone && waits_to_fill
    }
}

fn wait_after(live: &[LiveIndex], e: &io::Error, wait: &mut u64) {
    let meanwhile = if live.iter().all(has_copy) {
        "answering from the last copy and trying"
    } else {
        "trying"
    };
    talonsearch_core::log!("talonsearch: lost the database ({e}); {meanwhile} again in {wait}s");
    thread::sleep(Duration::from_secs(*wait));
    *wait = (*wait * 2).min(30);
}

/// Puts the timer in the source of each index that names a view, which only the database can tell. Waits
/// for the database as `keep_following` does, and leaves it to that to report what waiting cannot fix.
pub(crate) fn set_timers(live: &mut [LiveIndex], waits_to_fill: bool) -> io::Result<()> {
    let mut wait = 1;
    let mut last: Option<(String, Database)> = None;
    for i in 0..live.len() {
        let url = live[i].source.resolved_url()?;
        let (url, db) = if let Some(same) = last.take().filter(|(of, _)| *of == url) {
            same
        } else {
            let db = Database::connect_info(&url)?.with_kept_session();
            (url, db)
        };
        live[i].source = loop {
            match db.with_timer(&live[i].source) {
                Ok(source) => break source,
                Err(e) if can_wait(&url, live, waits_to_fill, &e) => {
                    wait_after(live, &e, &mut wait);
                }
                Err(e) if db.is_retryable(&e) => return Err(e),
                Err(_) => break live[i].source.clone(),
            }
        };
        last = Some((url, db));
    }
    Ok(())
}

/// Follows the database for as long as waiting can fix what goes wrong, answering searches from the
/// last copy meanwhile. Returns the error when it cannot, or, unless it `waits_to_fill`, when an index has
/// never held its whole table.
pub(crate) fn keep_following(
    url: &str,
    group: &str,
    live: &[LiveIndex],
    beside: &[Source],
    data_dir: &Path,
    waits_to_fill: bool,
    mut ready: impl FnMut(),
) -> io::Error {
    let mark = |stale: bool| {
        for l in live {
            if stale {
                l.publish_stream_stale();
            } else {
                l.mark_stream_ready();
            }
        }
    };
    let mut wait = 1;
    let drift = Cell::new(false);
    loop {
        let mut followed = false;
        let on_ready = || {
            followed = true;
            mark(false);
            ready();
        };
        let res = Database::connect_info(url)
            .and_then(|db| follow(db, group, live, beside, data_dir, &drift, on_ready));
        let e = res.err().unwrap_or_else(|| {
            io::Error::new(io::ErrorKind::UnexpectedEof, "the change stream ended")
        });
        mark(true);
        if !can_wait(url, live, waits_to_fill, &e) {
            return e;
        }
        if followed {
            wait = 1;
        }
        wait_after(live, &e, &mut wait);
    }
}

/// Fills indexes that need it, then follows the database until the connection ends. `ready` runs
/// once the changes are streaming. Each call checks from the start that the saved position still means
/// something, because another server may have taken over. `drift` says that the call before this one
/// ended because the columns of a table had changed. `beside` are the sources of other groups with the
/// same publication, which has to suit all of them whoever makes it.
fn follow(
    mut db: Database,
    group: &str,
    live: &[LiveIndex],
    beside: &[Source],
    data_dir: &Path,
    drift: &Cell<bool>,
    mut ready: impl FnMut(),
) -> io::Result<()> {
    let first = live.first().ok_or_else(|| fail("no live tables"))?;
    let (queries, mapped): (Vec<&LiveIndex>, Vec<&LiveIndex>) =
        live.iter().partition(|l| l.source.follow.is_some());
    let entries = mapped.iter().map(|l| table_entry(&db, l)).collect::<io::Result<Vec<_>>>()?;
    let url = first.source.resolved_url()?;
    for l in live {
        if l.source.resolved_url()? != url {
            return Err(fail(format!(
                "indexes `{}` and `{}` share a database and replication slot, so they need the same `url`; to use another login, give one of them its own `slot`",
                first.name, l.name
            )));
        }
    }
    if let Some(l) = live.iter().find(|l| l.publication != first.publication) {
        return Err(fail(format!(
            "indexes `{}` and `{}` share a replication slot, so they need the same `publication`; or give one of them its own `slot`",
            first.name, l.name
        )));
    }
    for (i, (m, _)) in entries.iter().enumerate() {
        if let Some(j) =
            entries[..i].iter().position(|(o, _)| o.schema == m.schema && o.table == m.table)
        {
            return Err(fail(format!(
                "indexes `{}` and `{}` both follow table {}; give one of them its own `slot`, or set `every` on it",
                mapped[j].name, mapped[i].name, m.table
            )));
        }
    }
    // Each table once, with the indexes that need it.
    let mut tables: Vec<(String, String)> = Vec::new();
    let mut users: Vec<Vec<&LiveIndex>> = Vec::new();
    let mut add = |schema: &str, table: &str, l| {
        let is_it = |(s, t): &(String, String)| s == schema && t == table;
        let at = tables.iter().position(is_it).unwrap_or_else(|| {
            tables.push((schema.to_owned(), table.to_owned()));
            users.push(Vec::new());
            tables.len() - 1
        });
        users[at].push(l);
    };
    for (l, (m, _)) in mapped.iter().zip(&entries) {
        add(&m.schema, &m.table, *l);
    }
    // One session answers all that is asked until something long begins.
    db = db.with_kept_session();
    for l in &queries {
        for t in db.followed(&l.source)? {
            add(&t.schema, &t.table, *l);
        }
    }
    // Of a query, one number that stands for all its tables.
    let oid_of = |l: &LiveIndex, oids: &[Option<u32>]| {
        let of_l = users.iter().zip(oids).filter(|(u, _)| u.iter().any(|u| u.name == l.name));
        let all: Vec<Option<u32>> = of_l.map(|(_, oid)| *oid).collect();
        match all[..] {
            [one] if l.source.follow.is_none() => one,
            _ => Some(xxh64(json!(all).to_string().as_bytes()) as u32),
        }
    };
    let mut others = Vec::new();
    if let Database::Pg(_) = db {
        for src in beside {
            others.extend(db.needs(src)?);
        }
    }
    // A table that left the publication and is still the same had changes that were not sent. One that was
    // made again, or is new here, is read alone.
    let has_left = |i: usize, oids: &[Option<u32>]| {
        users[i].iter().any(|l| is_up_to_date(data_dir, group, l, oid_of(l, oids)))
    };
    // Without a position, all is read again and followed with a new slot. So nothing is left of the time in
    // which a change may have been missed, also when this is killed.
    let look = |db: &Database| {
        let published = db.publishes(&first.publication, &tables, &others)?;
        let oids = published.oids(&tables);
        let left = |i| published.lacks(&tables[i]) && has_left(i, &oids);
        if (0..tables.len()).any(left) || !published.problems.is_empty() {
            forget_group(data_dir, group)?;
        }
        io::Result::Ok(published)
    };
    // Before anything else can end this.
    let published = look(&db)?;
    for l in &queries {
        db.require_for(&l.source)
            .map_err(|e| io::Error::new(e.kind(), format!("index `{}`: {e}", l.name)))?;
    }
    published.require_right()?;
    let slot = db.slot(&first.source);
    if let Database::Pg(cfg) = &mut db {
        cfg.slot = slot;
        first.publication.clone_into(&mut cfg.publication);
        pg::validate_pg_ident(&cfg.slot, "slot")?;
        pg::validate_pg_ident(&cfg.publication, "publication")?;
    }
    let key = key_of(group);
    match &mut db {
        Database::Pg(cfg) => {
            let ckpt = position_file(data_dir, group);
            let server_file = data_dir.join(format!(".pg-{key}.server"));
            let server = pg::server_identity(cfg)?;
            let known = fs::read_to_string(&server_file).ok().and_then(|t| {
                let mut words = t.split_whitespace();
                let (system, timeline) = (words.next()?.to_owned(), words.next()?.parse().ok()?);
                Some((system, timeline, words.next()?.parse::<u64>().ok()?))
            });
            // How far the indexes may be, which the saved position does not tell: see `limit.rs` of the
            // follower.
            let mut read_to = known.as_ref().map_or(0, |k| k.2);
            let remember = |read_to: u64| {
                let text = format!("{} {} {read_to}", server.system, server.timeline);
                write_atomic_file(&server_file, text.as_bytes())
            };
            cfg.expect_server = Some(server.clone());
            pg::check_kept_session(cfg)?;
            // A standby has copies of its primary's slots, under the same names, that cannot be used. When it
            // takes over, following goes on with the slot that it was followed with.
            let own = standby_slot(&cfg.slot);
            if server.is_standby
                || (pg::slot_position(cfg)?.is_none() && {
                    let mut own_cfg = cfg.clone();
                    own_cfg.slot.clone_from(&own);
                    pg::slot_position(&own_cfg)?.is_some()
                })
            {
                cfg.slot.clone_from(&own);
            }
            let asked = Database::Pg(cfg.clone());
            let ask = &*cfg;
            let mut plain = ask.clone();
            plain.kept = None;
            let cfg = &plain;
            let db = Database::Pg(cfg.clone());
            if let Some(why) = asked.wrong_slot(&first.source)? {
                return Err(fail(why));
            }
            let whole = published.as_whole;
            prepare_publication(
                &asked,
                server.is_standby,
                &cfg.publication,
                &tables,
                whole,
                &|i| {
                    if has_left(i, &published.oids(&tables)) {
                        forget_group(data_dir, group)?;
                    }
                    Ok(())
                },
            )?;
            // Another group or server may have made the publication since the first look, in its own way.
            let published = look(&asked)?;
            published.require_right()?;
            let oids = published.oids(&tables);
            let oid_of = |l: &LiveIndex| oid_of(l, &oids);
            let mut saved = fs::read_to_string(&ckpt).ok().and_then(|t| parse_lsn(&t).ok());
            // Why the saved position cannot be used, if there is one.
            let mut lost = None;
            if saved.is_some() && known.is_none() {
                lost = Some("the position was saved without naming its server");
            } else if let (Some(had), Some((system, timeline, _))) = (saved, &known) {
                if *system != server.system {
                    lost = Some("this is a different database server");
                } else if *timeline != server.timeline {
                    // Changes this index took after the point where the new primary branched off
                    // were lost in the failover, and new ones reuse their positions.
                    let end = pg::timeline_end(cfg, &server, *timeline)?;
                    match end.filter(|end| read_to <= *end) {
                        None => lost = Some("the failover lost changes this index already had"),
                        // Between that point and the position, only other tables had changed.
                        Some(end) if had > end => {
                            write_atomic_file(&ckpt, format_lsn(end).as_bytes())?;
                            saved = Some(end);
                        }
                        Some(_) => {}
                    }
                }
            }
            match pg::slot_position(ask)? {
                None => lost = Some("the replication slot is gone"),
                // The server is only ever told of positions already saved here. A slot further
                // ahead is a new one under the old name, and changes before it are lost.
                Some(slot) if saved.is_some_and(|saved| slot > saved) => {
                    lost = Some("the replication slot was recreated");
                }
                Some(_) => {}
            }
            if server.is_standby && saved.is_some() && pg::slot_position(ask)?.is_none() {
                wait_for_primary(cfg, &server)?;
            }
            let resume = saved.is_some() && lost.is_none();
            if let (Some(why), Some(_)) = (lost, saved) {
                talonsearch_core::log!("talonsearch: reading the tables again, because {why}");
            }
            if !resume {
                for l in live {
                    l.invalidate_cursor();
                }
                create_slot(&db, &cfg.slot, server.is_standby, cfg.slot == own)?;
            }
            // Taken before the rows are read, so changes made meanwhile are replayed.
            let start = if resume { None } else { pg::slot_position(cfg)? };
            if !resume {
                for f in [&ckpt, &server_file] {
                    if f.exists() {
                        fs::remove_file(f)?;
                    }
                }
            }
            // Rows from before the position would take the place of newer ones, and no change comes for them.
            if server.is_standby {
                pg::wait_for_replay(cfg, &server, saved.filter(|_| resume).unwrap_or(0))?;
            }
            let (to_fill, others): (Vec<_>, Vec<_>) = live
                .iter()
                .map(|l| (l, oid_of(l)))
                .partition(|(l, oid)| !resume || needs_fill(data_dir, group, l, *oid));
            // The time of the file of a query tells when it was last compared.
            for (l, oid) in others.into_iter().filter(|(l, _)| l.source.follow.is_none()) {
                save_position(data_dir, group, l, oid)?;
            }
            if !resume {
                read_to = 0;
            } else if !server.is_standby {
                // After a kill, the limit may still be further than the server's log. That of a standby can end
                // before what the indexes have from another server, which it may never get.
                read_to = read_to.min(pg::log_end(ask)?);
            }
            ask.end_kept_session();
            if !to_fill.is_empty() {
                // Until the end is known, any failover means reading the tables again.
                if resume {
                    remember(u64::MAX)?;
                }
                // Changes before the position of the slot are not sent again.
                pg::wait_for_commits(cfg)?;
                for (l, oid) in to_fill {
                    fill(&db, group, l, data_dir, oid)?;
                }
                read_to = read_to.max(pg::log_end(cfg)?);
            }
            let mut p = CdcProcessor::new_multi(entries, Some(ckpt))?;
            for ((schema, table), oid) in tables.iter().zip(&oids) {
                if let Some(oid) = *oid {
                    p.set_oid(schema, table, oid);
                }
            }
            if let Some(lsn) = start {
                p.record_checkpoint(lsn)?;
            }
            p.set_limit(server_file, format!("{} {}", server.system, server.timeline), read_to)?;
            let followed = cfg.clone();
            for l in &queries {
                p.follow_query(followed_query(&db, l, data_dir, group, oid_of(l))?);
            }
            let (now, publication, names) = (db.clone(), cfg.publication.clone(), tables.clone());
            let filled = oids.clone();
            p.set_look(Arc::new(move || {
                if server.is_standby {
                    pg::wait_for_replay(&followed, &server, 0)?;
                }
                let mut published = now.publishes(&publication, &names, &[])?;
                let oids = published.oids(&names);
                for ((name, had), oid) in names.iter().zip(&filled).zip(&oids) {
                    if had == oid && published.lacks(name) {
                        let (schema, table) = name;
                        let why = format!("{schema}.{table} is not in {publication} any more");
                        published.problems.push(why);
                    }
                }
                if !published.problems.is_empty() {
                    return Err(fail(format!("{START_OVER} {}", published.problems.join("; "))));
                }
                if oids != filled {
                    return Err(fail(format!("{PG_READ_AGAIN} it was dropped or replaced")));
                }
                Ok(())
            }));
            pg::run_replication_stream(cfg, &mut p, &mut ready).map_err(|e| {
                let text = e.to_string();
                if text.contains(START_OVER) {
                    if let Err(e) = forget_group(data_dir, group) {
                        return e;
                    }
                } else if !pg::is_slot_lost(&e) && !text.contains(PG_READ_AGAIN) {
                    return e;
                }
                // The next round refuses a publication that is still wrong.
                io::Error::new(io::ErrorKind::ConnectionAborted, text)
            })
        }
        Database::Mysql(cfg) => {
            let mut cfg = cfg.clone();
            // The server drops a replica when another one connects with its ID. Containers often
            // share a path and a process ID, so the ID is random.
            let id = std::hash::RandomState::new().hash_one(group) as u32;
            cfg.server_id = 0x5400_0000 | (id & 0x00FF_FFFF);
            let ckpt = data_dir.join(format!(".mysql-{key}.checkpoint"));
            let server_file = data_dir.join(format!(".mysql-{key}.server"));
            let server = mysql::server_identity(&cfg)?;
            cfg.expect_server = Some(server.clone());
            // Two servers' binlogs have unrelated positions, even when they hold the same rows.
            if ckpt.exists() && !fs::read_to_string(&server_file).is_ok_and(|s| s == server) {
                talonsearch_core::log!(
                    "talonsearch: reading the tables again, because another server took over"
                );
                fs::remove_file(&ckpt)?;
            }
            let db = Database::Mysql(cfg.clone());
            db.require_all_changes()?;
            let resume = ckpt.exists();
            if !resume {
                for l in live {
                    l.invalidate_cursor();
                }
            }
            // Read the position before the rows, so changes made meanwhile are replayed.
            let start = if resume { None } else { Some(mysql::visible_position(&cfg)?) };
            let is_to_fill = |l: &&LiveIndex| !resume || needs_fill(data_dir, group, l, None);
            let to_fill: Vec<_> = live.iter().filter(is_to_fill).collect();
            if resume && !to_fill.is_empty() {
                // Changes before the saved position are not sent again.
                if let Some(saved) = talonsearch_mysql_cdc::read_checkpoint(&ckpt)? {
                    mysql::wait_until_visible(&cfg, &saved)?;
                }
            }
            for l in to_fill {
                fill(&db, group, l, data_dir, None)?;
            }
            if !fs::read(&server_file).is_ok_and(|had| had == server.as_bytes()) {
                write_atomic_file(&server_file, server.as_bytes())?;
            }
            if let Some(pos) = start {
                talonsearch_mysql_cdc::write_checkpoint_atomic(&ckpt, &pos)?;
            }
            let read_again_at = if drift.take() { fs::read(&ckpt).ok() } else { None };
            let mut p = MysqlCdcProcessor::new_multi(entries, Some(ckpt.clone()))?;
            for l in &queries {
                p.follow_query(followed_query(&db, l, data_dir, group, None)?);
            }
            mysql::run_replication_stream(&cfg, &mut p, &mut ready).map_err(|e| {
                let text = e.to_string();
                let drifted = text.contains(SCHEMA_DRIFT);
                let why = if text.contains(MYSQL_BINLOG_GONE) {
                    "the server deleted the binlog to resume from"
                } else if text.contains(BINLOG_BEGAN_AGAIN) {
                    "the server began its binlog again"
                } else if drifted {
                    "the columns of one have changed"
                } else if text.contains(READ_AGAIN) {
                    "one was dropped or replaced, or had a partition changed"
                } else {
                    return e;
                };
                // Reading the tables once more would end here again.
                let stop =
                    drifted && read_again_at.is_some() && fs::read(&ckpt).ok() == read_again_at;
                // Also before stopping, or the next start would go on without reading them.
                if let Err(e) = fs::remove_file(&ckpt) {
                    return fail(format!("cannot delete {}: {e}", ckpt.display()));
                }
                if stop {
                    return e;
                }
                drift.set(drifted);
                talonsearch_core::log!("talonsearch: reading the tables again, because {why}");
                io::Error::new(io::ErrorKind::ConnectionAborted, e.to_string())
            })
        }
    }
}

/// Waits a minute at a standby where following would begin anew, as the address of a primary can lead to the next
/// one a moment before that takes over. Fails when it has, and following then goes on there.
fn wait_for_primary(cfg: &PgReplConfig, server: &ServerIdentity) -> io::Result<()> {
    talonsearch_core::log!(
        "talonsearch: the address leads to a standby now; if that does not take over within a minute, the tables are read again there"
    );
    for _ in 0..60 {
        thread::sleep(Duration::from_secs(1));
        pg::wait_for_replay(cfg, server, 0)?;
    }
    Ok(())
}

/// Makes the slot, in place of one that has older changes. From PostgreSQL 17 on it can move to a standby that takes over.
/// `stays` says that the slot has the name for a standby. PostgreSQL would copy one of a primary to its standbys
/// under the same name, and `serve` could not use its own there.
fn create_slot(db: &Database, slot: &str, is_standby: bool, stays: bool) -> io::Result<()> {
    let version = db.rows("SELECT current_setting('server_version_num')")?;
    let version = version.first().and_then(|r| r.first()?.as_deref()?.parse::<u32>().ok());
    if is_standby {
        if version.is_some_and(|v| v < 160_000) {
            return Err(fail("a standby can be followed from PostgreSQL 16 on; use the address of the primary, or set `every` on the source to poll instead"));
        }
        talonsearch_core::log!(
            "talonsearch: making a slot on the standby, which waits for a snapshot that the primary writes every 15s when it has changes; this on the primary ends the wait: SELECT pg_log_standby_snapshot()"
        );
    }
    let can_move = !is_standby && !stays && version.is_some_and(|v| v >= 170_000);
    let failover = if can_move { ", failover => true" } else { "" };
    db.setup(&format!(
        "SELECT pg_drop_replication_slot(slot_name) FROM pg_replication_slots WHERE slot_name = {}",
        quote_literal(slot)
    ))?;
    let sql = format!(
        "SELECT pg_create_logical_replication_slot({}, 'pgoutput'{failover})",
        quote_literal(slot)
    );
    db.setup(&sql).map_err(|e| {
        io::Error::new(
            e.kind(),
            format!(
                "live sync needs wal_level=logical and a role with REPLICATION; set `every` on the source to poll instead. Cannot create replication slot {slot}: {e}"
            ),
        )
    })
}

/// The statement that a publication still needs, for the tables at these positions.
pub(crate) struct PublicationChange {
    pub tables: Vec<usize>,
    pub sql: String,
}

impl Database {
    pub(crate) fn publication_change(
        &self,
        publication: &str,
        tables: &[(String, String)],
        as_whole: bool,
    ) -> io::Result<Option<PublicationChange>> {
        let name = quote_literal(publication);
        let exists =
            !self.rows(&format!("SELECT 1 FROM pg_publication WHERE pubname = {name}"))?.is_empty();
        // One of the two does not list a whole table, and the other not what comes with a schema.
        let covered: Vec<Row> = self.rows(&format!(
            "SELECT schemaname, tablename FROM pg_publication_tables WHERE pubname = {name} \
             UNION SELECT n.nspname, c.relname FROM pg_publication p JOIN pg_publication_rel r ON r.prpubid = p.oid \
             JOIN pg_class c ON c.oid = r.prrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE p.pubname = {name}"
        ))?;
        let is_missing = |i: &usize| {
            let (s, t) = &tables[*i];
            !covered.contains(&vec![Some(s.clone()), Some(t.clone())])
        };
        let missing: Vec<usize> = (0..tables.len()).filter(is_missing).collect();
        if missing.is_empty() {
            return Ok(None);
        }
        let list: Vec<String> = missing
            .iter()
            .map(|&i| format!("{}.{}", self.quote(&tables[i].0), self.quote(&tables[i].1)))
            .collect();
        let (verb, clause) = if exists { ("ALTER", "ADD") } else { ("CREATE", "FOR") };
        let mut sql = format!(
            "{verb} PUBLICATION {} {clause} TABLE {}",
            self.quote(publication),
            list.join(", ")
        );
        if !exists && as_whole {
            sql += " WITH (publish_via_partition_root = true)";
        }
        Ok(Some(PublicationChange { tables: missing, sql }))
    }
}

/// Makes sure the publication exists and covers every table. Calls `before_adding` with the position of
/// each that it does not.
fn prepare_publication(
    db: &Database,
    is_standby: bool,
    publication: &str,
    tables: &[(String, String)],
    as_whole: bool,
    before_adding: &dyn Fn(usize) -> io::Result<()>,
) -> io::Result<()> {
    let needed = || -> io::Result<Option<String>> {
        let Some(change) = db.publication_change(publication, tables, as_whole)? else {
            return Ok(None);
        };
        change.tables.into_iter().try_for_each(before_adding)?;
        Ok(Some(change.sql))
    };
    let Some(sql) = needed()? else {
        return Ok(());
    };
    if is_standby {
        return Err(fail(format!("run this on the primary as the table owner, then start again once the standby has it: {sql}")));
    }
    if db.setup(&sql).is_ok() {
        return Ok(());
    }
    // Another search server may have run the same statement a moment earlier.
    let Some(sql) = needed()? else {
        return Ok(());
    };
    db.setup(&sql).map_err(|e| {
        let hint = "run this as the table owner, then start again";
        io::Error::new(e.kind(), format!("{hint}: {sql}. It failed here: {e}"))
    })
}

/// Groups live indexes that can share one replication connection.
pub(crate) fn group_key(src: &Source) -> io::Result<Option<String>> {
    if src.mode()? != Mode::Live {
        return Ok(None);
    }
    let db = Database::connect_info(&src.resolved_url()?)?;
    Ok(Some(format!("{}#{}", db.identity(), db.slot(src))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_database_has_a_slot_name_of_its_own_that_postgresql_takes() {
        assert_eq!(default_slot("shop"), "talonsearch_shop");
        assert_eq!(default_slot(&"d".repeat(51)).len(), 63);
        let names =
            ["Shop", "shop-1", "shop_1", "shop.1", "läden", &"d".repeat(52), &"d".repeat(63)];
        let slots: Vec<String> = names.iter().map(|n| default_slot(n)).collect();
        for (i, slot) in slots.iter().enumerate() {
            pg::validate_pg_ident(slot, "slot").unwrap();
            assert_eq!(*slot, slot.to_lowercase());
            assert!(!slots[..i].contains(slot), "{slot}");
        }
        assert_eq!(standby_slot("talonsearch_shop"), "talonsearch_shop_standby");
        let long = ["a", "b"].map(|end| standby_slot(&format!("{}{end}", "d".repeat(62))));
        assert_ne!(long[0], long[1]);
        for slot in
            long.iter().chain(&[standby_slot(&"d".repeat(55)), standby_slot(&"d".repeat(56))])
        {
            pg::validate_pg_ident(slot, "slot").unwrap();
        }
    }

    #[test]
    fn refill_clears_rejected_cursor_during_copy_and_after_stream_failure() {
        let dir = std::env::temp_dir().join(format!("talon_db_refill_lsn_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let eng = Arc::new(
            TalonEngine::create_empty(&dir.join("p"), talonsearch_core::IndexSchema::default())
                .unwrap(),
        );
        eng.mark_complete("rows_a").unwrap();
        let src: Source =
            serde_json::from_value(json!({"url": "mysql://u@127.0.0.1:1/d", "table": "t"}))
                .unwrap();
        let l = LiveIndex {
            name: "p".into(),
            source: src,
            engine: Arc::new(OnceLock::from(Arc::clone(&eng))),
            rows_id: "rows_a".into(),
            publication: String::new(),
            stale: Arc::new(AtomicBool::new(false)),
            stream_stale: Arc::new(AtomicBool::new(false)),
            comparison_stale: Arc::new(AtomicBool::new(false)),
        };

        // Simulate cursor from an old primary (binlog file 80) before failover invalidates it.
        eng.set_writer_health(WriterHealthState::Ready, 1_000, 1_000, (80u64 << 32) | 0x01f4);
        l.invalidate_cursor();
        assert_eq!(eng.writer_health().unwrap().source_lsn, 0);

        // During refill and after finish_fill + failed stream start, the old cursor never returns.
        eng.set_writer_health(WriterHealthState::Ready, 1_000, 1_000, (80u64 << 32) | 0x01f4);
        l.publish_filling();
        let filling = eng.writer_health().unwrap();
        assert_eq!(filling.state, WriterHealthState::Filling);
        assert_eq!(filling.source_lsn, 0);

        l.finish_fill();
        let filled = eng.writer_health().unwrap();
        assert_eq!(filled.source_lsn, 0);
        assert!(filled.last_sync_ms > 1_000);

        l.publish_stream_stale();
        let stale = eng.writer_health().unwrap();
        assert_eq!(stale.state, WriterHealthState::Stale);
        assert_eq!(stale.source_lsn, 0);

        drop((l, eng));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compare_stale_marker_preserves_foreign_files_and_symlinks() {
        let dir =
            std::env::temp_dir().join(format!("talon_db_cmp_stale_owner_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // A foreign note at `.articles.compare-stale` is never treated as ours, never overwritten, and survives forget_position.
        let marker = compare_stale_file(&dir, "articles");
        fs::write(&marker, b"user note: keep this file\n").unwrap();
        assert!(!has_comparison_stale(&dir, "articles", "rows_a"));
        let err = mark_comparison_stale_file(&dir, "articles", "rows_a")
            .expect_err("must refuse to overwrite foreign file");
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&marker).unwrap(), b"user note: keep this file\n");

        clear_comparison_stale_file(&dir, "articles").unwrap();
        assert_eq!(fs::read(&marker).unwrap(), b"user note: keep this file\n");
        forget_position(&dir, "articles").unwrap();
        assert_eq!(fs::read(&marker).unwrap(), b"user note: keep this file\n");
        fs::remove_file(&marker).unwrap();

        // An application-owned marker works normally and is removed by clear_comparison_stale_file / forget_position.
        mark_comparison_stale_file(&dir, "articles", "rows_a").unwrap();
        assert!(has_comparison_stale(&dir, "articles", "rows_a"));
        assert!(!has_comparison_stale(&dir, "articles", "rows_other"));
        forget_position(&dir, "articles").unwrap();
        assert!(!marker.exists());

        // A symlink pointing to a valid-looking file is also treated as foreign and left untouched.
        #[cfg(unix)]
        {
            let target = dir.join("elsewhere.txt");
            fs::write(&target, format!("{COMPARE_STALE_HEADER}rows_a\n")).unwrap();
            std::os::unix::fs::symlink(&target, &marker).unwrap();
            assert!(!has_comparison_stale(&dir, "articles", "rows_a"));
            assert_eq!(
                mark_comparison_stale_file(&dir, "articles", "rows_a").unwrap_err().kind(),
                io::ErrorKind::AlreadyExists
            );
            clear_comparison_stale_file(&dir, "articles").unwrap();
            forget_position(&dir, "articles").unwrap();
            assert!(fs::symlink_metadata(&marker).unwrap().file_type().is_symlink());
            assert_eq!(
                fs::read_to_string(&target).unwrap(),
                format!("{COMPARE_STALE_HEADER}rows_a\n")
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
