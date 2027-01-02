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
use talonsearch_cdc_common::followed::{inner_query, Dialect, FollowedTable, Gate};
use talonsearch_cdc_common::{
    write_atomic_file, Column, RowLayout, RowPredicate, RowReader, SkippedRows, TableMapping,
};
use talonsearch_core::keyed::KeyedSet;
use talonsearch_core::mapping::xxh64;
use talonsearch_core::{
    now_unix_ms, sync_dir, DocInput, DocMapper, FillThreads, FilterSpec, SyncReport, TalonEngine,
    WriterHealth, WriterHealthState,
};
use talonsearch_mysql_cdc::wire::{self as mysql, MysqlReplConfig, SslMode};
use talonsearch_mysql_cdc::{
    MysqlCdcProcessor, BINLOG_BEGAN_AGAIN, READ_AGAIN, ROW_IMAGE, SCHEMA_DRIFT,
};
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
        let rows = match &src.where_ {
            Some(pred) => {
                json!([self.identity(), user, src.table, src.query, src.soft_delete, pred])
            }
            None => json!([self.identity(), user, src.table, src.query, src.soft_delete]),
        };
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

    /// A text in SQL of this database.
    pub(crate) fn literal(&self, s: &str) -> String {
        match self {
            Self::Pg(_) => quote_literal(s),
            Self::Mysql(_) => mysql::quote_mysql_literal(s),
        }
    }

    /// Whether the name in `table` is that of a view, which may return an ID more than once, as a query may.
    pub(crate) fn is_view(&self, schema: &str, table: &str) -> io::Result<bool> {
        let (schema, table) = (self.literal(schema), self.literal(table));
        let views = match self {
            Self::Pg(_) => format!(
                "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {schema} AND c.relname = {table} AND c.relkind IN ('v', 'm')"
            ),
            Self::Mysql(_) => format!(
                "SELECT 1 FROM INFORMATION_SCHEMA.TABLES \
                 WHERE TABLE_SCHEMA = {schema} AND TABLE_NAME = {table} AND TABLE_TYPE = 'VIEW'"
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
        limit: Option<usize>,
        on_doc: impl FnMut(DocInput) -> io::Result<()>,
    ) -> io::Result<()> {
        self.read_rows(src, mapper, limit, None, on_doc)
    }

    /// Reads the documents of the whole source. A row that cannot become one is left out and counted, unless
    /// that is every row.
    pub(crate) fn read_all(
        &self,
        src: &Source,
        mapper: &Arc<DocMapper>,
        skipped: &SkippedRows,
        on_doc: impl FnMut(DocInput) -> io::Result<()>,
    ) -> io::Result<()> {
        let now = skipped.for_read();
        self.read_rows(src, mapper, None, Some(&now), on_doc)?;
        skipped.take(&now);
        Ok(())
    }

    fn read_rows(
        &self,
        src: &Source,
        mapper: &Arc<DocMapper>,
        mut limit: Option<usize>,
        skipped: Option<&SkippedRows>,
        on_doc: impl FnMut(DocInput) -> io::Result<()>,
    ) -> io::Result<()> {
        let reader =
            RowReader::for_index_with_where(mapper, src.soft_delete.clone(), src.where_.clone());
        let ignore_case = matches!(self, Self::Mysql(_));
        let label = src.describe();
        let has_unique_ids = match (&src.query, &src.table) {
            (None, Some(t)) => {
                let (schema, table) = self.table_parts(t)?;
                !self.is_view(&schema, &table)?
            }
            _ => false,
        };
        if src.where_.is_some() {
            if let Some(problem) = self.pg_array_where_column(src)? {
                return Err(fail(problem));
            }
            if has_unique_ids {
                // Enforce single-column document-ID uniqueness consistently across `check`, polled
                // `every` syncs, manual `sync`, and live `serve` fills.
                if let Some(problem) = self.non_unique_where_id(src, mapper.id_name(), false)? {
                    return Err(fail(problem));
                }
            }
            // On MySQL/MariaDB, reject binary/blob/BIT/non-UTF-8 document IDs on BOTH filtered
            // tables and filtered views before sampling or publishing a copy so lossy UTF-8
            // decoding cannot collide distinct raw keys.
            if let Some(problem) = self.unsupported_mysql_where_copy_id(src, mapper.id_name())? {
                return Err(fail(problem));
            }
        }
        if !has_unique_ids {
            limit = None;
        }
        if limit == Some(0) {
            return Ok(());
        }
        let needs_post_filter = src.soft_delete.is_some()
            || src.where_.as_ref().is_some_and(RowPredicate::has_value_check);
        let sql = match (&src.query, &src.table) {
            (Some(q), _) => inner_query(q, self.dialect()).to_owned(),
            (None, Some(t)) => {
                let (schema, table) = self.table_parts(t)?;
                let from = format!("{}.{}", self.quote(&schema), self.quote(&table));
                // On MySQL/MariaDB with `source.where`, read column metadata from
                // `INFORMATION_SCHEMA.COLUMNS` so `INVISIBLE` predicate columns (which `SELECT *`
                // omits) are discovered identically on empty and populated tables.
                let mut have: Vec<Column> =
                    if matches!(self, Self::Mysql(_)) && src.where_.is_some() {
                        self.table_columns(&schema, &table)?
                    } else {
                        Vec::new()
                    };
                if have.is_empty() {
                    // One row reveals the columns, so large ones nobody asked for are never read.
                    self.query(&format!("SELECT * FROM {from} LIMIT 1"), |cols, _| {
                        have = cols.to_vec();
                        Ok(())
                    })?;
                    if have.is_empty() {
                        // An empty table returns zero rows from `SELECT * ... LIMIT 1`, so read
                        // catalog column metadata to still validate mapped fields, ID type, and
                        // `source.where` column names and JSON restrictions.
                        let catalog_cols = self.table_columns(&schema, &table)?;
                        if !catalog_cols.is_empty() {
                            validate_empty_table_columns(
                                &reader,
                                &label,
                                &catalog_cols,
                                ignore_case,
                            )?;
                        }
                        return Ok(());
                    }
                }
                let sql_limit = limit.filter(|_| !needs_post_filter);
                build_select_sql_for_columns(
                    &reader,
                    &label,
                    &have,
                    &from,
                    src.where_.as_ref(),
                    self.dialect(),
                    sql_limit,
                )?
            }
            (None, None) => return Err(fail("source needs `table` or `query`")),
        };
        collect_matching_docs(
            &reader,
            &label,
            ignore_case,
            has_unique_ids,
            limit,
            skipped,
            |on_row| self.query(&sql, on_row),
            on_doc,
        )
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
///
/// When `src.where_` is set, persists `.{index_name}.where-filtered` BEFORE committing the copy so
/// transitioning back to an unfiltered live source after a manual `sync` or timed `every` copy
/// always establishes a fresh replication/binlog boundary (even if the process crashes right after
/// commit).
pub(crate) fn sync_index(
    db: &Database,
    src: &Source,
    eng: &TalonEngine,
    allow_empty: bool,
    data_dir: &Path,
    index_name: &str,
    skipped: &SkippedRows,
) -> io::Result<SyncReport> {
    let rows_id = db.rows_id(src);
    let read = |on_doc: &mut OnDoc<'_>| db.read_all(src, eng.mapper(), skipped, on_doc);
    let before_commit = || {
        if src.where_.is_some() {
            mark_where_filtered_file(data_dir, index_name, &rows_id)?;
        }
        Ok(())
    };
    sync_rows_with_hook(eng, &rows_id, allow_empty, &Gate::default(), before_commit, read)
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
    sync_rows_with_hook(eng, rows, allow_empty, gate, || Ok(()), read)
}

fn sync_rows_with_hook(
    eng: &TalonEngine,
    rows: &str,
    allow_empty: bool,
    gate: &Gate,
    before_commit: impl FnOnce() -> io::Result<()> + Send,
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
                before_commit()?;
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
    /// Counts the rows that the index leaves out.
    pub skipped: SkippedRows,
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

#[expect(clippy::too_many_arguments, reason = "what to read and what to do with it")]
fn collect_matching_docs(
    reader: &RowReader,
    label: &str,
    ignore_case: bool,
    has_unique_ids: bool,
    limit: Option<usize>,
    skipped: Option<&SkippedRows>,
    run_query: impl FnOnce(&mut dyn FnMut(&[Column], Row) -> io::Result<()>) -> io::Result<()>,
    mut on_doc: impl FnMut(DocInput) -> io::Result<()>,
) -> io::Result<()> {
    if limit == Some(0) {
        return Ok(());
    }
    let mut layout: Option<RowLayout> = None;
    let mut ids: KeyedSet<u64> = KeyedSet::default();
    let mut included = 0usize;
    let mut first_skipped: Option<String> = None;
    let mut enough = false;
    let mut on_row = |cols: &[Column], row: Row| -> io::Result<()> {
        let layout = match &layout {
            Some(l) => l,
            None => layout.insert(reader.layout(label, cols, ignore_case)?),
        };
        let cell = |i: usize| row.get(i).and_then(|v| v.as_deref()).map(Cow::Borrowed);
        if reader.is_excluded(layout, cell) {
            return Ok(());
        }
        let doc = match (reader.read_doc(layout, cell), skipped) {
            (Ok(doc), _) => doc,
            (Err(e), None) => return Err(e),
            (Err(e), Some(skipped)) => {
                let why = first_skipped.is_none().then(|| e.to_string());
                skipped.skip(label, e)?;
                first_skipped = first_skipped.take().or(why);
                return Ok(());
            }
        };
        if !has_unique_ids && !ids.insert(doc.id) {
            let id = talonsearch_core::DocRef::for_log(doc.id, &doc.key);
            return Err(fail(format!(
                "{label} returns {id} more than once, and an index keeps one row for each; put the rows of an ID together, as with GROUP BY and {}",
                if ignore_case { "GROUP_CONCAT" } else { "string_agg" }
            )));
        }
        on_doc(doc)?;
        included += 1;
        if limit.is_some_and(|n| included >= n) {
            enough = true;
            return Err(io::Error::other("enough rows"));
        }
        Ok(())
    };
    let res = run_query(&mut on_row);
    if enough {
        return Ok(());
    }
    res?;
    match first_skipped {
        // That is a mistake in the settings, and no reason to empty the index.
        Some(why) if included == 0 => {
            Err(fail(format!("{label}: no row can become a document; the first: {why}")))
        }
        _ => Ok(()),
    }
}

fn validate_empty_table_columns(
    reader: &RowReader,
    label: &str,
    have: &[Column],
    ignore_case: bool,
) -> io::Result<()> {
    reader.layout(label, have, ignore_case).map(|_| ())
}

fn build_select_sql_for_columns(
    reader: &RowReader,
    label: &str,
    have: &[Column],
    from: &str,
    predicate: Option<&RowPredicate>,
    dialect: Dialect,
    limit: Option<usize>,
) -> io::Result<String> {
    let ignore_case = matches!(dialect, Dialect::MySql);
    // Validate full layout (including ID column type and JSON restrictions) even if the subsequent
    // SELECT returns zero rows (for example, an empty MySQL table resolved via INFORMATION_SCHEMA).
    reader.layout(label, have, ignore_case)?;
    let quote = |name: &str| match dialect {
        Dialect::Postgres => format!("\"{}\"", name.replace('"', "\"\"")),
        Dialect::MySql => format!("`{}`", name.replace('`', "``")),
    };
    let cols: Vec<String> =
        reader.select_list(label, have, ignore_case)?.iter().map(|c| quote(&c.name)).collect();
    Ok(build_table_select_sql(&cols, from, predicate, dialect, limit))
}

fn build_table_select_sql(
    quoted_cols: &[String],
    from: &str,
    predicate: Option<&RowPredicate>,
    dialect: Dialect,
    limit: Option<usize>,
) -> String {
    let where_clause = predicate
        .and_then(|p| p.to_sql_where(dialect))
        .map_or_default(|expr| format!(" WHERE {expr}"));
    let tail = limit.map_or_else(String::new, |n| format!(" LIMIT {n}"));
    format!("SELECT {} FROM {from}{where_clause}{tail}", quoted_cols.join(", "))
}

fn table_entry(db: &Database, l: &LiveIndex) -> io::Result<(TableMapping, Arc<TalonEngine>)> {
    let (schema, table) = db.table_parts(l.source.table.as_deref().unwrap_or_default())?;
    let m = TableMapping {
        schema,
        table,
        soft_delete_col: l.source.soft_delete.clone(),
        row_predicate: l.source.where_.clone(),
        skipped: l.skipped.clone(),
    };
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

/// Marker prefix identifying a `.{name}.where-filtered` file created by TalonSearch.
const WHERE_FILTERED_HEADER: &str = "talonsearch-where-filtered-v1\n";

/// Persists that an index was synced with a `source.where` predicate (together with its
/// `rows_id`), surviving `forget_old_positions` and MySQL checkpoint deletion so:
/// 1. Removing `source.where` (filtered -> unfiltered) establishes a fresh replication/binlog
///    boundary instead of replaying historical rows under an unfiltered configuration.
/// 2. A previously synced filtered MySQL table renamed away while offline remains recognized as
///    absent even after a sibling table's `READ_AGAIN` deletes the group checkpoint.
pub(crate) fn where_filtered_file(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join(format!(".{name}.where-filtered"))
}

enum WhereFilteredFile {
    None,
    Ours(String),
    Foreign,
}

fn look_at_where_filtered_file(data_dir: &Path, name: &str) -> io::Result<WhereFilteredFile> {
    let path = where_filtered_file(data_dir, name);
    let meta = match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(WhereFilteredFile::None),
        Err(e) => return Err(e),
        Ok(m) => m,
    };
    if !meta.file_type().is_file() || meta.len() > 1024 {
        return Ok(WhereFilteredFile::Foreign);
    }
    let bytes = fs::read(&path)?;
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Ok(WhereFilteredFile::Foreign);
    };
    let Some(rows_id) = text.strip_prefix(WHERE_FILTERED_HEADER).and_then(|s| s.strip_suffix('\n'))
    else {
        return Ok(WhereFilteredFile::Foreign);
    };
    if rows_id.is_empty() || rows_id.contains(['\n', '\r']) {
        return Ok(WhereFilteredFile::Foreign);
    }
    Ok(WhereFilteredFile::Ours(rows_id.to_owned()))
}

fn has_where_filtered_marker(data_dir: &Path, name: &str) -> bool {
    matches!(look_at_where_filtered_file(data_dir, name), Ok(WhereFilteredFile::Ours(_)))
}

fn mark_where_filtered_file(data_dir: &Path, name: &str, rows_id: &str) -> io::Result<()> {
    let path = where_filtered_file(data_dir, name);
    match look_at_where_filtered_file(data_dir, name)? {
        WhereFilteredFile::Ours(saved) if saved == rows_id => return Ok(()),
        WhereFilteredFile::Foreign => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to overwrite foreign file at {}", path.display()),
            ));
        }
        WhereFilteredFile::None | WhereFilteredFile::Ours(_) => {}
    }
    let body = format!("{WHERE_FILTERED_HEADER}{rows_id}\n");
    write_atomic_file(&path, body.as_bytes())
}

fn clear_where_filtered_file(data_dir: &Path, name: &str) -> io::Result<()> {
    match look_at_where_filtered_file(data_dir, name)? {
        WhereFilteredFile::Ours(_) => {
            fs::remove_file(where_filtered_file(data_dir, name))?;
            sync_dir(data_dir)
        }
        WhereFilteredFile::None | WhereFilteredFile::Foreign => Ok(()),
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
        if !meta.is_file() || !(POSITION_LEN..=POSITION_LEN + 28).contains(&meta.len()) {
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

/// Hashes PostgreSQL `pg_attribute` + `pg_enum` + `pg_attrdef` generation expression +
/// `pg_class.relfilenode` + immediate single-column ownership unique index OIDs
/// (`owner_index_oids`) + recursive replica-identity settings (`oid=relreplident:indisreplident_oid`)
/// for a table's `source.where` columns so dropping/re-adding a predicate column, rewriting its
/// type/typmod/heap (`ALTER COLUMN ... TYPE ... USING ...`), changing a virtual/stored generated
/// column expression, renaming an enum value, dropping and recreating the unique ID index, or
/// switching `REPLICA IDENTITY` under the same table OID is detected on both live catalog polls
/// and follower restarts.
pub(crate) fn pg_where_col_sig(
    cols: &[(String, i16, u32, i32, String, String)],
    relfilenodes: &str,
    owner_index_oids: &str,
    repl_ident: &str,
) -> String {
    let mut sorted = cols.to_vec();
    sorted.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.cmp(&b.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
            .then(a.4.cmp(&b.4))
            .then(a.5.cmp(&b.5))
    });
    let mut buf = String::new();
    for (name, attnum, atttypid, atttypmod, enum_labels, gen_expr) in &sorted {
        let _ = std::fmt::Write::write_fmt(
            &mut buf,
            format_args!("{name}:{attnum}:{atttypid}:{atttypmod}:{enum_labels}:{gen_expr}\n"),
        );
    }
    let _ = std::fmt::Write::write_fmt(&mut buf, format_args!("files:{relfilenodes}\n"));
    let _ = std::fmt::Write::write_fmt(&mut buf, format_args!("owner_idx:{owner_index_oids}\n"));
    let _ = std::fmt::Write::write_fmt(&mut buf, format_args!("repl:{repl_ident}\n"));
    format!("{:016x}", xxh64(buf.as_bytes()))
}

/// Verifies that every requested `where` column exists in `found` before computing its signature.
pub(crate) fn pg_where_col_sig_checked(
    table_label: &str,
    requested: &[String],
    found: &[(String, i16, u32, i32, String, String)],
    relfilenodes: &str,
    owner_index_oids: &str,
    repl_ident: &str,
) -> io::Result<String> {
    for col in requested {
        if !found.iter().any(|(name, ..)| name == col) {
            return Err(fail(format!("{table_label} has no `where` column `{col}`")));
        }
    }
    Ok(pg_where_col_sig(found, relfilenodes, owner_index_oids, repl_ident))
}

/// Without the OID (and optional 16-hex `where` column signature), which follow after spaces.
const POSITION_LEN: u64 = 33;
/// In place of a position while a table is read.
const UNFINISHED: &[u8] = b"unfinished";

/// Whether a file holds what `position` returns. Someone else's file may have such a name too.
fn is_position(file: &[u8]) -> bool {
    let Some((position, rest)) = file.split_at_checked(POSITION_LEN as usize) else {
        return false;
    };
    let is_position = position.iter().enumerate().all(|(i, b)| match i {
        16 => *b == b' ',
        _ => b.is_ascii_hexdigit(),
    });
    is_position && (rest.is_empty() || saved_pg_meta(file).is_some())
}

/// The OID and optional 16-hex `where` column signature in the contents of a `fill_file`.
fn saved_pg_meta(file: &[u8]) -> Option<(u32, Option<&str>)> {
    let tail = std::str::from_utf8(file.get(POSITION_LEN as usize..)?).ok()?.strip_prefix(' ')?;
    if let Some((oid_str, sig)) = tail.split_once(' ') {
        if sig.len() == 16 && sig.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some((oid_str.parse().ok()?, Some(sig)));
        }
        return None;
    }
    Some((tail.parse().ok()?, None))
}

fn needs_fill(
    data_dir: &Path,
    group: &str,
    l: &LiveIndex,
    oid: Option<u32>,
    where_sig: Option<&str>,
) -> bool {
    if !has_copy(l) || !is_up_to_date(data_dir, group, l, oid, where_sig) {
        return true;
    }
    // An empty unfiltered index costs nothing to read again, and may be a copy from before the
    // saved position. For a filtered index that already has a completed copy AND an up-to-date
    // `.fill` marker matching the group, table OID, and `where` signature, an empty engine is a
    // legitimate 0-row subset and must not invalidate the group checkpoint on every restart.
    l.source.where_.is_none() && l.engine().is_ok_and(|engine| is_empty(engine))
}

/// Whether an index has a saved fill marker for the same group and table OID (ignoring any
/// `where` column signature, used to detect a table that left a publication).
fn has_saved_oid(data_dir: &Path, group: &str, l: &LiveIndex, oid: Option<u32>) -> bool {
    fs::read(fill_file(data_dir, &l.name)).is_ok_and(|p| {
        p.starts_with(position(group, l).as_bytes())
            && saved_pg_meta(&p).is_none_or(|(saved_oid, _)| Some(saved_oid) == oid)
    })
}

/// `true` when an index requires a fresh replication/binlog boundary:
/// - `source.where` is present and the index needs a fill (newly added/changed predicate, empty
///   engine, or PostgreSQL `where` signature mismatch), OR
/// - `source.where` was removed from a previously filtered index (`.{name}.where-filtered` marker
///   still exists), so historical events from before the unfiltered fill are never replayed.
fn needs_fresh_where_boundary(
    data_dir: &Path,
    group: &str,
    l: &LiveIndex,
    oid: Option<u32>,
    where_sig: Option<&str>,
) -> bool {
    if l.source.where_.is_some() {
        needs_fill(data_dir, group, l, oid, where_sig)
    } else {
        has_where_filtered_marker(data_dir, &l.name)
    }
}

/// `true` when a filtered index has already completed at least one committed sync/reconciliation
/// under its current `rows_id` (evidenced by a saved `.fill` marker or completed engine record,
/// never by `.where-filtered` alone since `.where-filtered` is persisted before `sync_commit` for
/// conservative boundary invalidation).
fn was_previously_synced_filtered(data_dir: &Path, group: &str, l: &LiveIndex) -> bool {
    l.source.where_.is_some()
        && l.source.follow.is_none()
        && (is_up_to_date(data_dir, group, l, None, None) || has_copy(l))
}

#[derive(Debug, PartialEq, Eq)]
struct MysqlStartPlan {
    resume: bool,
    /// Indices into `live` whose previously synced filtered table is currently absent on disk
    /// (for example, renamed away while the follower was stopped or kept absent across a sibling
    /// table's `READ_AGAIN` refill).
    absent_filtered: Vec<usize>,
    reason: Option<&'static str>,
}

/// Decides whether a MySQL/MariaDB follower group may resume its saved binlog checkpoint or must
/// establish a fresh current binlog boundary (clearing any absent renamed-away filtered tables and
/// refilling present siblings).
///
/// `allow_absent` is `true` when `.mysql-<key>.server` already identifies this exact server, so a
/// previously synced filtered table that was renamed away remains recognized as absent even if a
/// sibling table's `READ_AGAIN` DDL or an interrupted refill deleted `.mysql-<key>.checkpoint`.
fn plan_mysql_start(
    ckpt_exists: bool,
    allow_absent: bool,
    data_dir: &Path,
    group: &str,
    live: &[LiveIndex],
    mut table_exists: impl FnMut(&LiveIndex) -> io::Result<bool>,
) -> io::Result<MysqlStartPlan> {
    let mut absent_filtered = Vec::new();
    if allow_absent {
        for (idx, l) in live.iter().enumerate() {
            if was_previously_synced_filtered(data_dir, group, l) && !table_exists(l)? {
                absent_filtered.push(idx);
            }
        }
    }
    if !absent_filtered.is_empty() {
        return Ok(MysqlStartPlan {
            resume: false,
            absent_filtered,
            reason: ckpt_exists.then_some(
                "a filtered table is absent and must be cleared from a fresh binlog boundary",
            ),
        });
    }
    if !ckpt_exists {
        return Ok(MysqlStartPlan { resume: false, absent_filtered: Vec::new(), reason: None });
    }
    if live.iter().any(|l| needs_fresh_where_boundary(data_dir, group, l, None, None)) {
        return Ok(MysqlStartPlan {
            resume: false,
            absent_filtered: Vec::new(),
            reason: Some("a filtered table must be filled from a fresh replication boundary"),
        });
    }
    Ok(MysqlStartPlan { resume: true, absent_filtered: Vec::new(), reason: None })
}

/// Removes an existing MySQL checkpoint file before writing replacement per-index fill markers so
/// a crash or error mid-refill never leaves the old checkpoint resumable on restart.
fn remove_mysql_checkpoint_if_exists(ckpt: &Path, data_dir: &Path) -> io::Result<()> {
    match fs::remove_file(ckpt) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        done => done.and_then(|()| sync_dir(data_dir)),
    }
}

/// Clears a previously synced filtered index whose MySQL/MariaDB source table was moved away or
/// dropped while offline, leaving it empty and marked complete at the new group boundary.
fn clear_absent_filtered_index(l: &LiveIndex, group: &str, data_dir: &Path) -> io::Result<()> {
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
    let engine = l.engine()?;
    engine.clear()?;
    engine.mark_complete(&l.rows_id)?;
    save_position(data_dir, group, l, None, None)?;
    let _ = clear_comparison_stale_file(data_dir, &l.name);
    l.finish_fill();
    Ok(())
}

/// Evaluates a live PostgreSQL document-ID uniqueness recheck during `set_look`: lost uniqueness
/// triggers `START_OVER` (so the next startup fails cleanly until restored), while transient DB
/// errors propagate untouched so the healthy checkpoint is preserved.
fn check_pg_where_uniqueness_result(result: io::Result<Option<String>>) -> io::Result<()> {
    match result {
        Ok(None) => Ok(()),
        Ok(Some(why)) => Err(fail(format!("{START_OVER} {why}"))),
        Err(e) => Err(e),
    }
}

/// Evaluates a live PostgreSQL `REPLICA IDENTITY` recheck during `set_look`: switching replica
/// identity away from the document ID on the table or any partition triggers `START_OVER`, while
/// transient DB errors propagate untouched so the healthy checkpoint is preserved.
fn check_pg_where_identity_result(result: io::Result<Vec<String>>) -> io::Result<()> {
    match result {
        Ok(problems) if problems.is_empty() => Ok(()),
        Ok(problems) => Err(fail(format!("{START_OVER} {}", problems.join("; ")))),
        Err(e) => Err(e),
    }
}

/// Evaluates a live PostgreSQL catalog signature read during `set_look`: an observed signature
/// mismatch or missing column (`InvalidInput`) triggers `START_OVER`, while transient operational
/// errors (connection reset, timeout, etc.) propagate untouched so the healthy group checkpoint is
/// preserved across reconnects.
fn check_pg_where_sig_result(
    label: &str,
    expected_sig: &str,
    result: io::Result<String>,
) -> io::Result<()> {
    match result {
        Ok(sig) if sig == expected_sig => Ok(()),
        Ok(_) => {
            Err(fail(format!("{START_OVER} {label}: a `where` column was altered or replaced")))
        }
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => Err(fail(format!(
            "{START_OVER} {label}: a `where` column was altered or replaced ({e})"
        ))),
        Err(e) => Err(e),
    }
}

/// Whether an index is up to the saved position of its group, by its file.
fn is_up_to_date(
    data_dir: &Path,
    group: &str,
    l: &LiveIndex,
    oid: Option<u32>,
    where_sig: Option<&str>,
) -> bool {
    fs::read(fill_file(data_dir, &l.name)).is_ok_and(|p| {
        p.starts_with(position(group, l).as_bytes())
            && match saved_pg_meta(&p) {
                // A file without an OID is from before OIDs were saved (or MySQL).
                None => where_sig.is_none(),
                Some((saved_oid, saved_sig)) => Some(saved_oid) == oid && saved_sig == where_sig,
            }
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
    where_sig: Option<&str>,
) -> io::Result<()> {
    if l.source.where_.is_some() {
        mark_where_filtered_file(data_dir, &l.name, &l.rows_id)?;
    } else {
        clear_where_filtered_file(data_dir, &l.name)?;
    }
    let suffix = match (oid, where_sig) {
        (Some(oid), Some(sig)) => format!(" {oid} {sig}"),
        (Some(oid), None) => format!(" {oid}"),
        (None, _) => String::new(),
    };
    let (file, text) = (fill_file(data_dir, &l.name), position(group, l) + &suffix);
    if l.source.follow.is_none() && fs::read(&file).is_ok_and(|had| had == text.as_bytes()) {
        return Ok(());
    }
    write_atomic_file(&file, text.as_bytes())
}

/// `oid` (and optional `where_sig`) are from before the rows are read, so that a table that is
/// replaced or has a `where` column altered meanwhile is read again.
fn fill(
    db: &Database,
    group: &str,
    l: &LiveIndex,
    data_dir: &Path,
    oid: Option<u32>,
    where_sig: Option<&str>,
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
    let r = sync_index(db, &l.source, l.engine()?, has_copy(l), data_dir, &l.name, &l.skipped)
        .map_err(|e| io::Error::new(e.kind(), format!("index `{}`: {e}", l.name)))?;
    talonsearch_core::log!(
        "talonsearch: `{}` filled from {}: {} written, {} unchanged, {} deleted, {} left out",
        l.name,
        l.source.describe(),
        r.written,
        r.unchanged,
        r.deleted,
        l.skipped.count()
    );
    save_position(data_dir, group, l, oid, where_sig)?;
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

/// Rejects two mapped indexes in the same replication group that target the same table, comparing
/// `(schema, table)` ASCII-case-insensitively when MySQL/MariaDB reports
/// `@@global.lower_case_table_names != 0`.
fn check_duplicate_table_mappings(
    mapped: &[&LiveIndex],
    entries: &[(TableMapping, Arc<TalonEngine>)],
    case_insensitive_tables: bool,
) -> io::Result<()> {
    let same = |a: &str, b: &str| {
        if case_insensitive_tables {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    for (i, (m, _)) in entries.iter().enumerate() {
        if let Some(j) = entries[..i]
            .iter()
            .position(|(o, _)| same(&o.schema, &m.schema) && same(&o.table, &m.table))
        {
            return Err(fail(format!(
                "indexes `{}` and `{}` both follow table {}; give one of them its own `slot`, or set `every` on it",
                mapped[j].name, mapped[i].name, m.table
            )));
        }
    }
    Ok(())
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
    // One session answers all that is asked until something long begins.
    db = db.with_kept_session();
    let case_insensitive_tables = db.mysql_case_insensitive_tables()?;
    check_duplicate_table_mappings(&mapped, &entries, case_insensitive_tables)?;
    // Each table once, with the indexes that need it.
    let mut tables: Vec<(String, String)> = Vec::new();
    let mut users: Vec<Vec<&LiveIndex>> = Vec::new();
    let mut add = |schema: &str, table: &str, l| {
        let is_it = |(s, t): &(String, String)| {
            if case_insensitive_tables {
                s.eq_ignore_ascii_case(schema) && t.eq_ignore_ascii_case(table)
            } else {
                s == schema && t == table
            }
        };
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
        users[i].iter().any(|l| has_saved_oid(data_dir, group, l, oid_of(l, oids)))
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
    let key = key_of(group);
    let mysql_server_known =
        matches!(db, Database::Mysql(_)) && data_dir.join(format!(".mysql-{key}.server")).exists();
    for l in &mapped {
        let mapper = l.engine()?.mapper();
        let mut problems = db.unsupported_mysql_where_columns(&l.source, mapper)?;
        let allow_absent_mysql =
            mysql_server_known && was_previously_synced_filtered(data_dir, group, l);
        if let Some(problem) =
            db.non_unique_where_id(&l.source, mapper.id_name(), allow_absent_mysql)?
        {
            problems.push(problem);
        }
        if !problems.is_empty() {
            return Err(fail(format!("index `{}`: {}", l.name, problems.join("; "))));
        }
        for what in db.can_miss(&l.source, mapper, &first.publication)? {
            talonsearch_core::log!(
                "talonsearch: index `{}` can miss changes, which `talonsearch sync` finds: {what}",
                l.name
            );
        }
    }
    published.require_right()?;
    let slot = db.slot(&first.source);
    if let Database::Pg(cfg) = &mut db {
        cfg.slot = slot;
        first.publication.clone_into(&mut cfg.publication);
        pg::validate_pg_ident(&cfg.slot, "slot")?;
        pg::validate_pg_ident(&cfg.publication, "publication")?;
    }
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
            // Capture each filtered table's `pg_attribute` + `pg_enum` + `relfilenode` +
            // replica-identity signature before filling so DROP+ADD, type/typmod/heap rewrites,
            // enum renames, dropped unique ID indexes, or replica-identity changes under the same
            // table OID establish a fresh replication boundary on both live catalog polls and
            // restarts. Also enforce `REPLICA IDENTITY` on the document ID column up front (across
            // the table and all partitions) so ID-changing updates cannot leave old IDs searchable.
            let mut where_specs: Vec<(usize, String, Source, FollowedTable, Vec<String>, String)> =
                Vec::new();
            let mut where_sigs: Vec<Option<String>> = Vec::with_capacity(live.len());
            for l in live {
                let sig = match (oid_of(l), l.source.where_.as_ref()) {
                    (Some(oid), Some(pred)) => {
                        let cols: Vec<String> = pred.columns().map(str::to_owned).collect();
                        let label = l.source.describe();
                        let id_col = l.engine()?.mapper().id_name().to_owned();
                        let (schema, table) = match &l.source.table {
                            Some(t) => asked.table_parts(t)?,
                            None => unreachable!("validated `where` requires `table`"),
                        };
                        let ident_target = FollowedTable { schema, table, column: id_col.clone() };
                        let ident_problems =
                            asked.without_identity(&ident_target, &cfg.publication)?;
                        if !ident_problems.is_empty() {
                            return Err(fail(format!(
                                "index `{}`: {}",
                                l.name,
                                ident_problems.join("; ")
                            )));
                        }
                        let sig = asked.pg_where_signature(&label, oid, &id_col, &cols)?;
                        if let Some(ti) = oids.iter().position(|o| *o == Some(oid)) {
                            where_specs.push((
                                ti,
                                label,
                                l.source.clone(),
                                ident_target,
                                cols,
                                sig.clone(),
                            ));
                        }
                        Some(sig)
                    }
                    _ => None,
                };
                where_sigs.push(sig);
            }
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
            if saved.is_some()
                && lost.is_none()
                && live.iter().zip(&where_sigs).any(|(l, sig)| {
                    needs_fresh_where_boundary(data_dir, group, l, oid_of(l), sig.as_deref())
                })
            {
                lost = Some("a filtered table must be filled from a fresh replication boundary");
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
                .zip(&where_sigs)
                .map(|(l, sig)| (l, oid_of(l), sig.as_deref()))
                .partition(|(l, oid, sig)| !resume || needs_fill(data_dir, group, l, *oid, *sig));
            // The time of the file of a query tells when it was last compared.
            for (l, oid, sig) in others.into_iter().filter(|(l, _, _)| l.source.follow.is_none()) {
                save_position(data_dir, group, l, oid, sig)?;
            }
            if !resume {
                read_to = 0;
            } else if !server.is_standby {
                // After a kill, the limit may still be further than the server's log. That of a standby can end
                // before what the indexes have from another server, which it may never get.
                read_to = read_to.min(pg::log_end(ask)?);
            }
            let pg_table_cols = asked.pg_tables_columns(&tables)?;
            ask.end_kept_session();
            if !to_fill.is_empty() {
                // Until the end is known, any failover means reading the tables again.
                if resume {
                    remember(u64::MAX)?;
                }
                // Changes before the position of the slot are not sent again.
                pg::wait_for_commits(cfg)?;
                for (l, oid, sig) in to_fill {
                    fill(&db, group, l, data_dir, oid, sig)?;
                }
                read_to = read_to.max(pg::log_end(cfg)?);
            }
            let mut p = CdcProcessor::new_multi(entries, Some(ckpt))?;
            for ((schema, table), oid) in tables.iter().zip(&oids) {
                if let Some(oid) = *oid {
                    p.set_oid(schema, table, oid);
                }
                if let Some(cols) = pg_table_cols.get(&(schema.clone(), table.clone())) {
                    if !cols.is_empty() {
                        p.set_table_columns(schema, table, cols.clone());
                    }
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
                for (ti, label, src, ident_target, cols, expected_sig) in &where_specs {
                    let Some(oid) = oids[*ti] else {
                        return Err(fail(format!(
                            "{START_OVER} {label}: a `where` column was altered or replaced"
                        )));
                    };
                    check_pg_where_sig_result(
                        label,
                        expected_sig,
                        now.pg_where_signature(label, oid, &ident_target.column, cols),
                    )?;
                    check_pg_where_uniqueness_result(now.non_unique_where_id(
                        src,
                        &ident_target.column,
                        false,
                    ))?;
                    check_pg_where_identity_result(
                        now.without_identity(ident_target, &publication),
                    )?;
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
            let server_matches = fs::read_to_string(&server_file).is_ok_and(|s| s == server);
            // Two servers' binlogs have unrelated positions, even when they hold the same rows.
            if ckpt.exists() && !server_matches {
                talonsearch_core::log!(
                    "talonsearch: reading the tables again, because another server took over"
                );
                remove_mysql_checkpoint_if_exists(&ckpt, data_dir)?;
            }
            let db = Database::Mysql(cfg.clone());
            db.require_all_changes()?;
            let plan =
                plan_mysql_start(ckpt.exists(), server_matches, data_dir, group, live, |l| {
                    let Some(table_name) = &l.source.table else { return Ok(true) };
                    let (schema, table) = db.table_parts(table_name)?;
                    db.mysql_table_exists(&schema, &table)
                })?;
            if let Some(why) = plan.reason {
                talonsearch_core::log!("talonsearch: reading the tables again, because {why}");
            }
            let resume = plan.resume;
            if !resume {
                for l in live {
                    l.invalidate_cursor();
                }
                // Remove any stale checkpoint BEFORE writing replacement per-index fill markers
                // so a crash or error mid-refill never leaves the old checkpoint resumable again.
                remove_mysql_checkpoint_if_exists(&ckpt, data_dir)?;
            }
            // Read the position before the rows, so changes made meanwhile are replayed.
            let start = if resume { None } else { Some(mysql::visible_position(&cfg)?) };
            // Re-check absent filtered tables AFTER capturing `start` so any table recreated
            // between `plan_mysql_start` and `visible_position` is filled instead of cleared.
            let mut still_absent = Vec::with_capacity(plan.absent_filtered.len());
            for &idx in &plan.absent_filtered {
                let exists = match &live[idx].source.table {
                    Some(table_name) => {
                        let (schema, table) = db.table_parts(table_name)?;
                        db.mysql_table_exists(&schema, &table)?
                    }
                    None => true,
                };
                if !exists {
                    still_absent.push(idx);
                }
            }
            let to_fill: Vec<&LiveIndex> = live
                .iter()
                .enumerate()
                .filter(|(idx, l)| {
                    !still_absent.contains(idx)
                        && (!resume || needs_fill(data_dir, group, l, None, None))
                })
                .map(|(_, l)| l)
                .collect();
            if resume && !to_fill.is_empty() {
                // Changes before the saved position are not sent again.
                if let Some(saved) = talonsearch_mysql_cdc::read_checkpoint(&ckpt)? {
                    mysql::wait_until_visible(&cfg, &saved)?;
                }
            }
            for &idx in &still_absent {
                clear_absent_filtered_index(&live[idx], group, data_dir)?;
            }
            for l in to_fill {
                fill(&db, group, l, data_dir, None, None)?;
            }
            if !fs::read(&server_file).is_ok_and(|had| had == server.as_bytes()) {
                write_atomic_file(&server_file, server.as_bytes())?;
            }
            if let Some(pos) = start {
                talonsearch_mysql_cdc::write_checkpoint_atomic(&ckpt, &pos)?;
            }
            let read_again_at = if drift.take() { fs::read(&ckpt).ok() } else { None };
            let mut p = MysqlCdcProcessor::new_multi(entries, Some(ckpt.clone()))?;
            p.set_case_insensitive_tables(case_insensitive_tables);
            for &idx in &still_absent {
                if let Some(table_name) = &live[idx].source.table {
                    let (schema, table) = db.table_parts(table_name)?;
                    p.mark_gone(&schema, &table);
                }
            }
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
                } else if text.contains(ROW_IMAGE) {
                    "a change came without some of its columns; set binlog_row_image=FULL for every session that writes"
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
    fn a_backslash_cannot_end_a_text_of_mysql() {
        assert_eq!(mysql::quote_mysql_literal("it's"), "'it''s'");
        assert_eq!(mysql::quote_mysql_literal("a\\"), "_utf8mb4 x'615c'");
        assert_eq!(quote_literal("a\\"), "'a\\'");
    }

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
            skipped: SkippedRows::default(),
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

    #[test]
    fn rows_id_includes_where_and_preserves_legacy_hash_when_absent() {
        let db = Database::connect_info("postgres://u@127.0.0.1:5432/shop").unwrap();
        let make =
            |raw: serde_json::Value| serde_json::from_str::<Source>(&raw.to_string()).unwrap();
        let plain = make(json!({"url": "postgres://u@127.0.0.1:5432/shop", "table": "products"}));
        let legacy = json!(["pg://127.0.0.1:5432/shop", "u", "products", null, null]);
        assert_eq!(db.rows_id(&plain), format!("{:016x}", xxh64(legacy.to_string().as_bytes())));

        let with_a = make(json!({
            "url": "postgres://u@127.0.0.1:5432/shop",
            "table": "products",
            "where": {"published": true, "status": "active"}
        }));
        let with_a_reordered = make(json!({
            "url": "postgres://u@127.0.0.1:5432/shop",
            "table": "products",
            "where": {"status": "active", "published": true}
        }));
        let with_b = make(json!({
            "url": "postgres://u@127.0.0.1:5432/shop",
            "table": "products",
            "where": {"published": true, "status": "pending"}
        }));
        assert_ne!(db.rows_id(&plain), db.rows_id(&with_a));
        assert_eq!(db.rows_id(&with_a), db.rows_id(&with_a_reordered));
        assert_ne!(db.rows_id(&with_a), db.rows_id(&with_b));
    }

    #[test]
    fn build_table_select_sql_pushes_down_only_null_checks() {
        let pred =
            RowPredicate::from_json(&json!({"published": true, "status": ["active", "pending"]}))
                .unwrap();
        let pg_cols =
            vec!["\"id\"".into(), "\"title\"".into(), "\"published\"".into(), "\"status\"".into()];
        assert_eq!(
            build_table_select_sql(
                &pg_cols,
                "\"public\".\"products\"",
                Some(&pred),
                Dialect::Postgres,
                None,
            ),
            "SELECT \"id\", \"title\", \"published\", \"status\" FROM \"public\".\"products\" WHERE \"published\" IS DISTINCT FROM NULL AND \"status\" IS DISTINCT FROM NULL"
        );
        let my_cols = vec!["`id`".into(), "`title`".into()];
        let exists_only =
            RowPredicate::from_json(&json!({"archived_at": {"exists": false}})).unwrap();
        assert_eq!(
            build_table_select_sql(
                &my_cols,
                "`shop`.`products`",
                Some(&exists_only),
                Dialect::MySql,
                Some(3),
            ),
            "SELECT `id`, `title` FROM `shop`.`products` WHERE `archived_at` IS NULL LIMIT 3"
        );
        let neg_str = RowPredicate::from_json(&json!({"status": {"not": "blocked"}})).unwrap();
        assert_eq!(
            build_table_select_sql(
                &my_cols,
                "`shop`.`products`",
                Some(&neg_str),
                Dialect::MySql,
                None,
            ),
            "SELECT `id`, `title` FROM `shop`.`products`"
        );
    }

    #[test]
    fn check_sample_limit_counts_included_docs_past_excluded_rows() {
        use talonsearch_cdc_common::ColumnKind;
        use talonsearch_core::IndexSchema;

        let schema: IndexSchema =
            serde_json::from_value(json!({"fields": {"title": "title", "price": "number"}}))
                .unwrap();
        let mapper = Arc::new(DocMapper::new(&schema));
        let pred = RowPredicate::from_json(&json!({"status": [7, "active"]})).unwrap();
        let reader = RowReader::for_index_with_where(&mapper, None, Some(pred));
        let cols = [
            Column { name: "id".into(), kind: ColumnKind::Number },
            Column { name: "title".into(), kind: ColumnKind::Text },
            Column { name: "price".into(), kind: ColumnKind::Number },
            Column { name: "status".into(), kind: ColumnKind::Text },
        ];
        let row = |id: &str, title: &str, price: &str, status: &str| {
            vec![Some(id.into()), Some(title.into()), Some(price.into()), Some(status.into())]
        };

        // 3 excluded drafts followed by 2 matching rows (only 1 requested) + extra row after limit.
        let sample_rows = [
            row("1", "Draft 1", "10", "draft"),
            row("2", "Draft 2", "10", "draft"),
            row("3", "Draft 3", "10", "draft"),
            row("4", "Live 4", "19.5", "active"),
            row("5", "Live 5", "20", "7"),
            row("6", "Unreached 6", "bad-number", "active"),
        ];
        let mut docs = Vec::new();
        collect_matching_docs(
            &reader,
            "table products",
            false,
            true,
            Some(2),
            None,
            |on_row| {
                for r in &sample_rows {
                    on_row(&cols, r.clone())?;
                }
                Ok(())
            },
            |d| {
                docs.push(d.id);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(docs, [4, 5]);

        // 3 excluded drafts followed by a matching row with an invalid field must report the error.
        let bad_rows = [
            row("1", "Draft 1", "10", "draft"),
            row("2", "Draft 2", "10", "draft"),
            row("3", "Draft 3", "10", "draft"),
            row("4", "Broken Live", "not-a-number", "active"),
        ];
        let err = collect_matching_docs(
            &reader,
            "table products",
            false,
            true,
            Some(3),
            None,
            |on_row| {
                for r in &bad_rows {
                    on_row(&cols, r.clone())?;
                }
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("column `price` must be a number"), "{err}");

        // A read of the whole source leaves that row out, and fails when there is no other.
        let skipped = SkippedRows::default();
        let read = |rows: &[Row]| {
            let mut docs = Vec::new();
            collect_matching_docs(
                &reader,
                "table products",
                false,
                true,
                None,
                Some(&skipped),
                |on_row| rows.iter().try_for_each(|r| on_row(&cols, r.clone())),
                |d| {
                    docs.push(d.id);
                    Ok(())
                },
            )
            .map(|()| docs)
        };
        let [.., bad] = bad_rows.clone();
        let good = row("5", "Live", "20", "active");
        assert_eq!(read(&[bad.clone(), good]).unwrap(), [5]);
        assert_eq!(skipped.count(), 1);
        let err = read(&[bad]).unwrap_err().to_string();
        assert!(err.contains("no row can become a document") && err.contains("`price`"), "{err}");
        assert_eq!(read(&[]).unwrap(), [0u64; 0]);
    }

    #[test]
    fn pg_where_column_attnum_change_triggers_refill_across_restart() {
        let dir = std::env::temp_dir().join(format!("talon_pg_where_sig_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let src: Source = serde_json::from_str(
            r#"{
                "url": "postgres://u@127.0.0.1:5432/shop",
                "table": "items",
                "where": { "published": true, "price": 1.25 }
            }"#,
        )
        .unwrap();
        let db = Database::connect_info(&src.url).unwrap();
        let rows_id = db.rows_id(&src);
        let engine = Arc::new(
            TalonEngine::create_empty(&dir.join("items"), talonsearch_core::IndexSchema::default())
                .unwrap(),
        );
        engine
            .upsert(vec![DocInput { id: 1, title: "Live".into(), ..DocInput::default() }])
            .unwrap();
        engine.mark_complete(&rows_id).unwrap();

        let live = LiveIndex {
            name: "items".into(),
            source: src,
            engine: Arc::new(std::sync::OnceLock::from(engine)),
            publication: "talonsearch".into(),
            rows_id,
            stale: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            stream_stale: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            comparison_stale: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            skipped: SkippedRows::default(),
        };

        let group = "pg:127.0.0.1:5432/shop";
        let table_oid = 16_384;
        let typmod_6_2 = (6 << 16) + 2 + 4;
        let typmod_6_1 = (6 << 16) + 1 + 4;
        let req = vec!["published".to_owned(), "price".to_owned()];
        let sig_before = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 3, 16, -1, String::new(), String::new()),
                ("price".into(), 4, 1700, typmod_6_2, String::new(), "v:(price_cents > 0)".into()),
            ],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap();
        let sig_after_drop_add = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 5, 16, -1, String::new(), String::new()),
                ("price".into(), 4, 1700, typmod_6_2, String::new(), "v:(price_cents > 0)".into()),
            ],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap();
        let sig_after_type_change = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 3, 25, -1, String::new(), String::new()),
                ("price".into(), 4, 1700, typmod_6_2, String::new(), "v:(price_cents > 0)".into()),
            ],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap();
        let sig_after_typmod_change = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 3, 16, -1, String::new(), String::new()),
                ("price".into(), 4, 1700, typmod_6_1, String::new(), "v:(price_cents > 0)".into()),
            ],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap();
        let sig_after_rewrite = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 3, 16, -1, String::new(), String::new()),
                ("price".into(), 4, 1700, typmod_6_2, String::new(), "v:(price_cents > 0)".into()),
            ],
            "16384=50002",
            "16385",
            "16384=d:",
        )
        .unwrap();
        let sig_after_owner_idx_change = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 3, 16, -1, String::new(), String::new()),
                ("price".into(), 4, 1700, typmod_6_2, String::new(), "v:(price_cents > 0)".into()),
            ],
            "16384=50001",
            "16399",
            "16384=d:",
        )
        .unwrap();
        let sig_after_repl_ident_change = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 3, 16, -1, String::new(), String::new()),
                ("price".into(), 4, 1700, typmod_6_2, String::new(), "v:(price_cents > 0)".into()),
            ],
            "16384=50001",
            "16385",
            "16384=i:20002",
        )
        .unwrap();
        let sig_after_gen_expr_change = pg_where_col_sig_checked(
            "table items",
            &req,
            &[
                ("published".into(), 3, 16, -1, String::new(), String::new()),
                (
                    "price".into(),
                    4,
                    1700,
                    typmod_6_2,
                    String::new(),
                    "v:(price_cents >= 100)".into(),
                ),
            ],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap();
        let enum_req = vec!["status".to_owned()];
        let sig_enum_before = pg_where_col_sig_checked(
            "table items",
            &enum_req,
            &[("status".into(), 5, 20_001, -1, "100=active,101=pending".into(), String::new())],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap();
        let sig_enum_renamed = pg_where_col_sig_checked(
            "table items",
            &enum_req,
            &[("status".into(), 5, 20_001, -1, "100=live,101=pending".into(), String::new())],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap();
        assert_ne!(sig_before, sig_after_drop_add);
        assert_ne!(sig_before, sig_after_type_change);
        assert_ne!(sig_before, sig_after_typmod_change);
        assert_ne!(sig_before, sig_after_rewrite);
        assert_ne!(sig_before, sig_after_owner_idx_change);
        assert_ne!(sig_before, sig_after_repl_ident_change);
        assert_ne!(sig_before, sig_after_gen_expr_change);
        assert_ne!(sig_enum_before, sig_enum_renamed);

        // Live replica-identity loss triggers START_OVER while transient DB errors preserve the
        // healthy group checkpoint.
        check_pg_where_identity_result(Ok(Vec::new())).unwrap();
        let ri_err = check_pg_where_identity_result(Ok(vec![talonsearch_pg_cdc::no_identity(
            "public", "items",
        )]))
        .unwrap_err()
        .to_string();
        assert!(ri_err.contains(START_OVER), "{ri_err}");
        assert!(ri_err.contains("REPLICA IDENTITY"), "{ri_err}");
        let ri_transient = check_pg_where_identity_result(Err(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "connection reset",
        )))
        .unwrap_err();
        assert_eq!(ri_transient.kind(), io::ErrorKind::ConnectionReset);
        assert!(!ri_transient.to_string().contains(START_OVER));

        // Missing requested column fails `pg_where_col_sig_checked` rather than hashing a subset.
        let missing_err = pg_where_col_sig_checked(
            "table items",
            &req,
            &[("published".into(), 3, 16, -1, String::new(), String::new())],
            "16384=50001",
            "16385",
            "16384=d:",
        )
        .unwrap_err()
        .to_string();
        assert!(missing_err.contains("has no `where` column `price`"), "{missing_err}");

        // Save pre-stop fill marker and checkpoint, then simulate stop -> insert excluded row 99
        // under old `attnum` -> DROP+ADD `published` -> restart.
        save_position(&dir, group, &live, Some(table_oid), Some(&sig_before)).unwrap();
        assert!(has_where_filtered_marker(&dir, "items"));
        let ckpt = position_file(&dir, group);
        write_atomic_file(&ckpt, b"0/1000").unwrap();
        let saved = fs::read(fill_file(&dir, "items")).unwrap();
        assert!(is_position(&saved));
        assert_eq!(saved_pg_meta(&saved), Some((table_oid, Some(sig_before.as_str()))));

        // Unchanged signature resumes cleanly without invalidating the replication slot.
        assert!(!needs_fill(&dir, group, &live, Some(table_oid), Some(&sig_before)));
        assert!(!needs_fresh_where_boundary(
            &dir,
            group,
            &live,
            Some(table_oid),
            Some(&sig_before)
        ));
        assert!(has_saved_oid(&dir, group, &live, Some(table_oid)));

        // New `attnum`, `atttypid`, `atttypmod`, `relfilenode`, ownership unique index OID, or
        // virtual/stored generated column expression all require a fresh replication boundary so
        // `follow()` drops `resume`, creates a fresh slot (draining pre-DDL WAL), and refills.
        for changed in [
            &sig_after_drop_add,
            &sig_after_type_change,
            &sig_after_typmod_change,
            &sig_after_rewrite,
            &sig_after_owner_idx_change,
            &sig_after_gen_expr_change,
        ] {
            assert!(needs_fill(&dir, group, &live, Some(table_oid), Some(changed)));
            assert!(needs_fresh_where_boundary(&dir, group, &live, Some(table_oid), Some(changed)));
            assert!(has_saved_oid(&dir, group, &live, Some(table_oid)));
        }

        // Live catalog poll detects a changed PG 18 virtual generated predicate expression too.
        let gen_live_err =
            check_pg_where_sig_result("table items", &sig_before, Ok(sig_after_gen_expr_change))
                .unwrap_err()
                .to_string();
        assert!(gen_live_err.contains(START_OVER), "{gen_live_err}");

        // Removing `source.where` (filtered -> unfiltered) also requires a fresh replication
        // boundary on PostgreSQL so historical WAL rows are never replayed over the unfiltered
        // copy, and clears the `.where-filtered` marker once reconciliation saves position.
        let unfiltered_src: Source = serde_json::from_value(json!({
            "url": "postgres://u@127.0.0.1:5432/shop",
            "table": "items",
        }))
        .unwrap();
        let mut unfiltered_live = live.clone();
        unfiltered_live.rows_id = db.rows_id(&unfiltered_src);
        unfiltered_live.source = unfiltered_src;
        assert!(needs_fresh_where_boundary(&dir, group, &unfiltered_live, Some(table_oid), None));
        save_position(&dir, group, &unfiltered_live, Some(table_oid), None).unwrap();
        assert!(!has_where_filtered_marker(&dir, "items"));
        assert!(!needs_fresh_where_boundary(&dir, group, &unfiltered_live, Some(table_oid), None));
        // Restore `.where-filtered` and `.fill` for remaining assertions below.
        save_position(&dir, group, &live, Some(table_oid), Some(&sig_before)).unwrap();

        // Adding or changing `source.where` after `forget_old_positions` removes the old fill
        // marker ALSO requires a fresh replication boundary instead of replaying an older group
        // checkpoint into the newly filtered index.
        fs::remove_file(fill_file(&dir, "items")).unwrap();
        assert!(needs_fresh_where_boundary(
            &dir,
            group,
            &live,
            Some(table_oid),
            Some(&sig_after_drop_add)
        ));

        // Verify the restart path clears the old checkpoint, refills without row 99 (now excluded),
        // records the fresh post-DDL slot LSN (0/3000), and leaves row 99 absent.
        fs::remove_file(&ckpt).unwrap();
        live.engine().unwrap().delete_live(99).unwrap();
        live.engine().unwrap().mark_complete(&live.rows_id).unwrap();
        save_position(&dir, group, &live, Some(table_oid), Some(&sig_after_drop_add)).unwrap();
        write_atomic_file(&ckpt, b"0/3000").unwrap();
        assert!(live.engine().unwrap().get_doc(99).unwrap().is_none());
        assert!(!needs_fresh_where_boundary(
            &dir,
            group,
            &live,
            Some(table_oid),
            Some(&sig_after_drop_add)
        ));

        // Transient catalog read errors must NOT trigger `START_OVER` (preserving the healthy
        // checkpoint), whereas a signature mismatch or dropped column (`InvalidInput`) DOES.
        check_pg_where_sig_result("table items", &sig_before, Ok(sig_before.clone())).unwrap();
        let mismatch_err =
            check_pg_where_sig_result("table items", &sig_before, Ok(sig_after_drop_add))
                .unwrap_err()
                .to_string();
        assert!(mismatch_err.contains(START_OVER), "{mismatch_err}");
        let dropped_err = check_pg_where_sig_result(
            "table items",
            &sig_before,
            Err(fail("table items has no `where` column `published`")),
        )
        .unwrap_err()
        .to_string();
        assert!(dropped_err.contains(START_OVER), "{dropped_err}");
        let transient_err = check_pg_where_sig_result(
            "table items",
            &sig_before,
            Err(io::Error::new(io::ErrorKind::ConnectionReset, "connection reset")),
        )
        .unwrap_err();
        assert_eq!(transient_err.kind(), io::ErrorKind::ConnectionReset);
        assert!(!transient_err.to_string().contains(START_OVER), "{transient_err}");

        // Live document-ID uniqueness recheck during `set_look`: lost uniqueness triggers
        // `START_OVER`, while transient DB errors propagate without discarding the checkpoint.
        check_pg_where_uniqueness_result(Ok(None)).unwrap();
        let lost_uniq = check_pg_where_uniqueness_result(Ok(Some(
            "public.items: `where` requires a single-column PRIMARY KEY or UNIQUE index on `id`"
                .into(),
        )))
        .unwrap_err()
        .to_string();
        assert!(lost_uniq.contains(START_OVER), "{lost_uniq}");
        let uniq_transient = check_pg_where_uniqueness_result(Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "query timed out",
        )))
        .unwrap_err();
        assert_eq!(uniq_transient.kind(), io::ErrorKind::TimedOut);
        assert!(!uniq_transient.to_string().contains(START_OVER), "{uniq_transient}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mysql_invisible_predicate_column_builds_explicit_select_whether_empty_or_populated() {
        use talonsearch_cdc_common::ColumnKind;
        use talonsearch_core::IndexSchema;

        let schema: IndexSchema =
            serde_json::from_value(json!({"fields": {"title": "title"}})).unwrap();
        let mapper = Arc::new(DocMapper::new(&schema));
        // `published` is an INVISIBLE column present in INFORMATION_SCHEMA.COLUMNS even though
        // `SELECT *` omits it.
        let pred = RowPredicate::from_json(&json!({"published": true})).unwrap();
        let reader = RowReader::for_index_with_where(&mapper, None, Some(pred.clone()));
        let info_schema_cols = [
            Column { name: "id".into(), kind: ColumnKind::Number },
            Column { name: "title".into(), kind: ColumnKind::Text },
            Column { name: "published".into(), kind: ColumnKind::Bool },
        ];
        let sql = build_select_sql_for_columns(
            &reader,
            "table items",
            &info_schema_cols,
            "`app`.`items`",
            Some(&pred),
            Dialect::MySql,
            None,
        )
        .unwrap();
        assert_eq!(
            sql,
            "SELECT `id`, `title`, `published` FROM `app`.`items` WHERE `published` IS NOT NULL"
        );
    }

    #[test]
    fn empty_table_validates_predicate_columns_and_json_restrictions() {
        use talonsearch_cdc_common::ColumnKind;
        use talonsearch_core::IndexSchema;

        let schema: IndexSchema =
            serde_json::from_value(json!({"fields": {"title": "title"}})).unwrap();
        let mapper = Arc::new(DocMapper::new(&schema));
        let cols = [
            Column { name: "id".into(), kind: ColumnKind::Number },
            Column { name: "title".into(), kind: ColumnKind::Text },
            Column { name: "published".into(), kind: ColumnKind::Bool },
            Column { name: "meta".into(), kind: ColumnKind::Json },
        ];

        // Valid predicate on an empty table passes validation.
        let valid_pred =
            RowPredicate::from_json(&json!({"published": true, "meta": {"exists": true}})).unwrap();
        let valid_reader = RowReader::for_index_with_where(&mapper, None, Some(valid_pred));
        validate_empty_table_columns(&valid_reader, "table items", &cols, false).unwrap();

        // Missing predicate column fails even when the table has zero rows.
        let missing_pred = RowPredicate::from_json(&json!({"typo": true})).unwrap();
        let missing_reader = RowReader::for_index_with_where(&mapper, None, Some(missing_pred));
        let missing_err =
            validate_empty_table_columns(&missing_reader, "table items", &cols, false)
                .unwrap_err()
                .to_string();
        assert!(missing_err.contains("has no column `typo`"), "{missing_err}");

        // JSON value predicate fails even when the table has zero rows.
        let json_pred = RowPredicate::from_json(&json!({"meta": "foo"})).unwrap();
        let json_reader = RowReader::for_index_with_where(&mapper, None, Some(json_pred));
        let json_err = validate_empty_table_columns(&json_reader, "table items", &cols, false)
            .unwrap_err()
            .to_string();
        assert!(
            json_err.contains("only supports `exists` on JSON and array columns"),
            "{json_err}"
        );

        // Incompatible document ID column type (e.g. VARCHAR PK for a numeric ID index) is
        // rejected on BOTH an empty table and a populated table whose SQL WHERE pushdown prunes
        // every row.
        let text_id_cols = [
            Column { name: "id".into(), kind: ColumnKind::Text },
            Column { name: "title".into(), kind: ColumnKind::Text },
            Column { name: "published".into(), kind: ColumnKind::Bool },
        ];
        let pred = RowPredicate::from_json(&json!({"published": true})).unwrap();
        let id_reader = RowReader::for_index_with_where(&mapper, None, Some(pred.clone()));
        let empty_id_err =
            validate_empty_table_columns(&id_reader, "table items", &text_id_cols, false)
                .unwrap_err()
                .to_string();
        assert!(empty_id_err.contains("is not a number"), "{empty_id_err}");
        let pruned_id_err = build_select_sql_for_columns(
            &id_reader,
            "table items",
            &text_id_cols,
            "\"public\".\"items\"",
            Some(&pred),
            Dialect::Postgres,
            Some(5),
        )
        .unwrap_err()
        .to_string();
        assert!(pruned_id_err.contains("is not a number"), "{pruned_id_err}");
    }

    #[test]
    fn mysql_offline_rename_and_predicate_change_establish_fresh_boundary() {
        use std::sync::atomic::AtomicBool;
        use std::sync::OnceLock;
        use talonsearch_core::IndexSchema;

        let dir =
            std::env::temp_dir().join(format!("talon_mysql_start_plan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let schema: IndexSchema =
            serde_json::from_value(json!({"fields": {"title": "title"}})).unwrap();
        let make_live = |name: &str, where_val: serde_json::Value, seed_doc: Option<u64>| {
            let src: Source = serde_json::from_value(json!({
                "url": "mysql://u@127.0.0.1:3306/app",
                "table": name,
                "where": where_val,
            }))
            .unwrap();
            let db = Database::connect_info(&src.resolved_url().unwrap()).unwrap();
            let engine =
                Arc::new(TalonEngine::create_empty(&dir.join(name), schema.clone()).unwrap());
            let rows_id = db.rows_id(&src);
            if let Some(id) = seed_doc {
                engine
                    .upsert(vec![DocInput {
                        id,
                        title: format!("Doc {id}"),
                        ..DocInput::default()
                    }])
                    .unwrap();
            }
            engine.mark_complete(&rows_id).unwrap();
            LiveIndex {
                name: name.to_owned(),
                source: src,
                engine: Arc::new(OnceLock::from(engine)),
                rows_id,
                publication: String::new(),
                stale: Arc::new(AtomicBool::new(false)),
                stream_stale: Arc::new(AtomicBool::new(false)),
                comparison_stale: Arc::new(AtomicBool::new(false)),
                skipped: SkippedRows::default(),
            }
        };

        let group = "mysql:127.0.0.1:3306/app";
        // Case 1: Both a populated filtered index AND an initially-empty filtered index are
        // previously synced, then renamed away while offline (table_exists == false).
        let populated = make_live("items_pop", json!({"published": true}), Some(1));
        let empty = make_live("items_empty", json!({"published": true}), None);
        let sibling = make_live("orders", json!({"active": true}), Some(10));
        save_position(&dir, group, &populated, None, None).unwrap();
        save_position(&dir, group, &empty, None, None).unwrap();
        save_position(&dir, group, &sibling, None, None).unwrap();

        // When all present and unchanged, populated + sibling resume cleanly.
        let present_only = vec![populated.clone(), sibling.clone()];
        let steady =
            plan_mysql_start(true, true, &dir, group, &present_only, |_| Ok(true)).unwrap();
        assert_eq!(
            steady,
            MysqlStartPlan { resume: true, absent_filtered: Vec::new(), reason: None }
        );

        // Access-denied probe error (MySQL 1142) AND MariaDB storage-engine error 1932 ("doesn't
        // exist in engine", which also carries SQLSTATE 42S02) MUST propagate as errors and
        // preserve all indexed documents, NEVER treating the table as absent.
        let all = vec![populated.clone(), empty.clone(), sibling.clone()];
        for probe_err in [
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "MySQL error 1142 (SQLSTATE 42000): SELECT command denied to user 'u'@'%' for table 'items_pop'",
            ),
            io::Error::other(
                "MySQL error 1932 (SQLSTATE 42S02): Table 'app.items_pop' doesn't exist in engine",
            ),
        ] {
            let expected_msg = probe_err.to_string();
            assert!(!talonsearch_mysql_cdc::is_mysql_no_such_table_error(&probe_err));
            let err = plan_mysql_start(true, true, &dir, group, &all, |l| {
                if l.name == "items_pop" {
                    Err(io::Error::new(probe_err.kind(), expected_msg.clone()))
                } else {
                    Ok(true)
                }
            })
            .unwrap_err();
            assert_eq!(err.to_string(), expected_msg);
            assert_eq!(
                all[0].engine().unwrap().get_doc(1).unwrap().unwrap().title,
                "Doc 1",
                "non-1146 probe error must preserve populated index documents: {expected_msg}"
            );
        }

        // Stop -> update with minimal metadata -> RENAME TABLE items_pop / items_empty (confirmed
        // numeric ER_NO_SUCH_TABLE 1146 -> Ok(false)) -> restart:
        // both populated AND initially-empty absent filtered tables force a fresh binlog boundary
        // and get cleared without trying to SELECT from the missing tables or replay pre-rename
        // minimal-metadata TABLE_MAP events.
        let err_1146 = io::Error::other(
            "MySQL error 1146 (SQLSTATE 42S02): Table 'app.items_pop' doesn't exist",
        );
        assert!(talonsearch_mysql_cdc::is_mysql_no_such_table_error(&err_1146));
        let offline_rename =
            plan_mysql_start(true, true, &dir, group, &all, |l| Ok(l.name == "orders")).unwrap();
        assert!(!offline_rename.resume);
        assert_eq!(offline_rename.absent_filtered, vec![0, 1]);
        assert!(offline_rename.reason.is_some());

        clear_absent_filtered_index(&all[0], group, &dir).unwrap();
        clear_absent_filtered_index(&all[1], group, &dir).unwrap();
        assert!(all[0].engine().unwrap().get_doc(1).unwrap().is_none());
        assert!(has_copy(&all[0]));
        assert!(has_copy(&all[1]));
        assert!(is_up_to_date(&dir, group, &all[0], None, None));
        assert!(is_up_to_date(&dir, group, &all[1], None, None));

        // Case 1b: Sibling `orders` later hits `READ_AGAIN` DDL which removes the MySQL checkpoint
        // (`ckpt_exists == false`), while `.mysql-<key>.server` still matches (`allow_absent ==
        // true`). Previously reconciled absent filtered tables MUST still be recognized as absent
        // (and pass startup preflight via `was_previously_synced_filtered`) so `orders` refills
        // cleanly and keeps receiving live inserts while `items_pop` / `items_empty` stay empty.
        assert!(was_previously_synced_filtered(&dir, group, &all[0]));
        assert!(was_previously_synced_filtered(&dir, group, &all[1]));
        let after_sibling_read_again =
            plan_mysql_start(false, true, &dir, group, &all, |l| Ok(l.name == "orders")).unwrap();
        assert!(!after_sibling_read_again.resume);
        assert_eq!(after_sibling_read_again.absent_filtered, vec![0, 1]);

        // A never-synced missing filtered table must NOT be treated as previously reconciled.
        let typo_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "never_existed",
            "where": {"published": true},
        }))
        .unwrap();
        let db = Database::connect_info(&typo_src.resolved_url().unwrap()).unwrap();
        let typo_engine =
            Arc::new(TalonEngine::create_empty(&dir.join("never_existed"), schema).unwrap());
        let typo = LiveIndex {
            name: "never_existed".into(),
            rows_id: db.rows_id(&typo_src),
            source: typo_src,
            engine: Arc::new(OnceLock::from(typo_engine)),
            publication: String::new(),
            stale: Arc::new(AtomicBool::new(false)),
            stream_stale: Arc::new(AtomicBool::new(false)),
            comparison_stale: Arc::new(AtomicBool::new(false)),
            skipped: SkippedRows::default(),
        };
        assert!(!was_previously_synced_filtered(&dir, group, &typo));
        let never_synced_plan =
            plan_mysql_start(false, true, &dir, group, &[typo], |_| Ok(false)).unwrap();
        assert_eq!(never_synced_plan.absent_filtered, Vec::<usize>::new());

        // Case 2: Changing `source.where` on a present MySQL filtered table removes its `.fill`
        // marker via `forget_old_positions` and MUST invalidate checkpoint resume (`resume == false`)
        // so old binlog events are never replayed through the newly configured predicate.
        let ckpt = dir.join(format!(".mysql-{}.checkpoint", key_of(group)));
        write_atomic_file(&ckpt, br#"{"file":"mysql-bin.000001","pos":120}"#).unwrap();
        let new_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "orders",
            "where": {"active": false},
        }))
        .unwrap();
        let mut changed_sibling = sibling.clone();
        changed_sibling.rows_id = db.rows_id(&new_src);
        changed_sibling.source = new_src;
        fs::remove_file(fill_file(&dir, "orders")).unwrap();
        let after_pred_change = plan_mysql_start(
            ckpt.exists(),
            true,
            &dir,
            group,
            std::slice::from_ref(&changed_sibling),
            |_| Ok(true),
        )
        .unwrap();
        assert!(!after_pred_change.resume);
        assert_eq!(after_pred_change.absent_filtered, Vec::<usize>::new());
        assert!(after_pred_change.reason.is_some());

        // Case 2b: Removing the stale checkpoint BEFORE writing replacement per-index fill markers
        // ensures a crash mid-refill (after `orders` saves its new `.fill`, before the new group
        // checkpoint is written) still selects a fresh boundary on restart instead of resuming the
        // old checkpoint.
        remove_mysql_checkpoint_if_exists(&ckpt, &dir).unwrap();
        assert!(!ckpt.exists());
        changed_sibling.engine().unwrap().mark_complete(&changed_sibling.rows_id).unwrap();
        save_position(&dir, group, &changed_sibling, None, None).unwrap();
        let after_mid_refill_crash = plan_mysql_start(
            ckpt.exists(),
            true,
            &dir,
            group,
            std::slice::from_ref(&changed_sibling),
            |_| Ok(true),
        )
        .unwrap();
        assert!(!after_mid_refill_crash.resume);

        // Case 3: Removing `source.where` (filtered -> unfiltered) on MySQL must also force a
        // fresh binlog boundary even when a checkpoint exists, until the unfiltered copy saves
        // position and clears `.orders.where-filtered`.
        write_atomic_file(&ckpt, br#"{"file":"mysql-bin.000002","pos":240}"#).unwrap();
        let unfiltered_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "orders",
        }))
        .unwrap();
        let mut unfiltered_orders = sibling.clone();
        unfiltered_orders.rows_id = db.rows_id(&unfiltered_src);
        unfiltered_orders.source = unfiltered_src;
        fs::remove_file(fill_file(&dir, "orders")).unwrap();
        assert!(has_where_filtered_marker(&dir, "orders"));
        let after_removing_where = plan_mysql_start(
            ckpt.exists(),
            true,
            &dir,
            group,
            std::slice::from_ref(&unfiltered_orders),
            |_| Ok(true),
        )
        .unwrap();
        assert!(!after_removing_where.resume);
        assert!(after_removing_where.reason.is_some());
        unfiltered_orders.engine().unwrap().mark_complete(&unfiltered_orders.rows_id).unwrap();
        save_position(&dir, group, &unfiltered_orders, None, None).unwrap();
        assert!(!has_where_filtered_marker(&dir, "orders"));
        let after_unfiltered_fill = plan_mysql_start(
            ckpt.exists(),
            true,
            &dir,
            group,
            &[unfiltered_orders.clone()],
            |_| Ok(true),
        )
        .unwrap();
        assert!(after_unfiltered_fill.resume);

        // Case 4: Unfiltered live -> filtered timed (`every`) or manual (`sync`) copy via
        // `sync_rows_with_hook` (persisting `.orders.where-filtered` BEFORE commit) -> back to
        // unfiltered live MUST trigger `needs_fresh_where_boundary == true` on BOTH MySQL and
        // PostgreSQL so the old checkpoint is never replayed.
        assert!(!has_where_filtered_marker(&dir, "orders"));
        let filtered_poll_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "orders",
            "every": "5m",
            "where": {"active": true},
        }))
        .unwrap();
        let poll_rows_id = db.rows_id(&filtered_poll_src);
        let eng = unfiltered_orders.engine().unwrap();
        sync_rows_with_hook(
            eng,
            &poll_rows_id,
            true,
            &Gate::default(),
            || mark_where_filtered_file(&dir, "orders", &poll_rows_id),
            |on_doc| {
                on_doc(DocInput { id: 10, title: "Filtered Poll".into(), ..DocInput::default() })
            },
        )
        .unwrap();
        assert!(has_where_filtered_marker(&dir, "orders"));
        // Back to unfiltered live on MySQL:
        assert!(needs_fresh_where_boundary(&dir, group, &unfiltered_orders, None, None));
        let back_to_unfiltered_mysql = plan_mysql_start(
            ckpt.exists(),
            true,
            &dir,
            group,
            &[unfiltered_orders.clone()],
            |_| Ok(true),
        )
        .unwrap();
        assert!(!back_to_unfiltered_mysql.resume);
        // Back to unfiltered live on PostgreSQL:
        let pg_group = "pg:127.0.0.1:5432/app";
        assert!(needs_fresh_where_boundary(&dir, pg_group, &unfiltered_orders, Some(16_384), None));

        // Case 5: Duplicate table mappings differing only in case (`app.items` vs `app.Items`)
        // are rejected when `case_insensitive_tables == true` (`lower_case_table_names != 0`) and
        // allowed when `false`.
        let entries_ci = vec![
            (
                TableMapping {
                    schema: "app".into(),
                    table: "items".into(),
                    soft_delete_col: None,
                    row_predicate: None,
                    ..TableMapping::default()
                },
                Arc::clone(populated.engine().unwrap()),
            ),
            (
                TableMapping {
                    schema: "app".into(),
                    table: "Items".into(),
                    soft_delete_col: None,
                    row_predicate: None,
                    ..TableMapping::default()
                },
                Arc::clone(sibling.engine().unwrap()),
            ),
        ];
        let mapped_refs = [&populated, &sibling];
        check_duplicate_table_mappings(&mapped_refs, &entries_ci, false).unwrap();
        let dup_err = check_duplicate_table_mappings(&mapped_refs, &entries_ci, true)
            .unwrap_err()
            .to_string();
        assert!(dup_err.contains("both follow table Items"), "{dup_err}");

        // Case 6: A rejected empty filtered sync (`allow_empty == false`, where `before_commit`
        // wrote `.where-filtered` before `sync_commit` refused to empty the populated index) must
        // NOT mark the filtered config as previously synced — so an absent-table restart preserves
        // the old populated documents rather than wiping them.
        let rej_eng = Arc::new(
            TalonEngine::create_empty(&dir.join("rejected_empty"), IndexSchema::default()).unwrap(),
        );
        rej_eng
            .upsert_batch_live(vec![DocInput {
                id: 99,
                title: "Keep Populated Doc".into(),
                ..DocInput::default()
            }])
            .unwrap();
        rej_eng.mark_complete("old_unfiltered_rows_id").unwrap();
        let rej_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "rejected_empty",
            "where": {"published": true},
        }))
        .unwrap();
        let rej_rows_id = db.rows_id(&rej_src);
        let rej_err = sync_rows_with_hook(
            &rej_eng,
            &rej_rows_id,
            false,
            &Gate::default(),
            || mark_where_filtered_file(&dir, "rejected_empty", &rej_rows_id),
            |_on_doc| Ok(()),
        )
        .unwrap_err();
        assert_ne!(rej_err.to_string(), "");
        assert!(
            has_where_filtered_marker(&dir, "rejected_empty"),
            "conservative `.where-filtered` marker is on disk after failed empty commit"
        );
        assert_eq!(rej_eng.get_doc(99).unwrap().unwrap().title, "Keep Populated Doc");
        let rej_live = LiveIndex {
            name: "rejected_empty".into(),
            rows_id: rej_rows_id,
            source: rej_src,
            engine: Arc::new(OnceLock::from(Arc::clone(&rej_eng))),
            publication: String::new(),
            stale: Arc::new(AtomicBool::new(false)),
            stream_stale: Arc::new(AtomicBool::new(false)),
            comparison_stale: Arc::new(AtomicBool::new(false)),
            skipped: SkippedRows::default(),
        };
        assert!(
            !was_previously_synced_filtered(&dir, group, &rej_live),
            "`.where-filtered` alone must not treat a rejected empty sync as previously reconciled"
        );
        let absent_after_rejected =
            plan_mysql_start(false, true, &dir, group, &[rej_live], |_| Ok(false)).unwrap();
        assert_eq!(absent_after_rejected.absent_filtered, Vec::<usize>::new());
        assert_eq!(rej_eng.get_doc(99).unwrap().unwrap().title, "Keep Populated Doc");

        // Case 7: Restarting a group that contains a legitimately empty, already-reconciled
        // filtered subset alongside a populated sibling MUST resume the saved checkpoint without
        // forcing a fresh boundary or recopying the sibling, while changing the predicate on that
        // empty subset still forces a fresh boundary.
        let empty_ok_eng = Arc::new(
            TalonEngine::create_empty(&dir.join("empty_ok"), IndexSchema::default()).unwrap(),
        );
        let empty_ok_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "empty_ok",
            "where": {"published": true},
        }))
        .unwrap();
        let empty_ok_live = LiveIndex {
            name: "empty_ok".into(),
            rows_id: db.rows_id(&empty_ok_src),
            source: empty_ok_src,
            engine: Arc::new(OnceLock::from(Arc::clone(&empty_ok_eng))),
            publication: String::new(),
            stale: Arc::new(AtomicBool::new(false)),
            stream_stale: Arc::new(AtomicBool::new(false)),
            comparison_stale: Arc::new(AtomicBool::new(false)),
            skipped: SkippedRows::default(),
        };
        empty_ok_eng.mark_complete(&empty_ok_live.rows_id).unwrap();
        save_position(&dir, group, &empty_ok_live, None, None).unwrap();
        // Sibling `sib_ok` is also up-to-date and populated.
        let sib_ok_eng = Arc::new(
            TalonEngine::create_empty(&dir.join("sib_ok"), IndexSchema::default()).unwrap(),
        );
        sib_ok_eng
            .upsert_batch_live(vec![DocInput {
                id: 5,
                title: "Sibling Doc".into(),
                ..DocInput::default()
            }])
            .unwrap();
        let sib_ok_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "sib_ok",
        }))
        .unwrap();
        let sib_ok_live = LiveIndex {
            name: "sib_ok".into(),
            rows_id: db.rows_id(&sib_ok_src),
            source: sib_ok_src,
            engine: Arc::new(OnceLock::from(Arc::clone(&sib_ok_eng))),
            publication: String::new(),
            stale: Arc::new(AtomicBool::new(false)),
            stream_stale: Arc::new(AtomicBool::new(false)),
            comparison_stale: Arc::new(AtomicBool::new(false)),
            skipped: SkippedRows::default(),
        };
        sib_ok_eng.mark_complete(&sib_ok_live.rows_id).unwrap();
        save_position(&dir, group, &sib_ok_live, None, None).unwrap();
        assert!(!needs_fill(&dir, group, &empty_ok_live, None, None));
        assert!(!needs_fresh_where_boundary(&dir, group, &empty_ok_live, None, None));
        let empty_group = [empty_ok_live.clone(), sib_ok_live.clone()];
        let resume_with_empty =
            plan_mysql_start(true, true, &dir, group, &empty_group, |_| Ok(true)).unwrap();
        assert!(
            resume_with_empty.resume,
            "reconciled empty filtered subset must resume checkpoint"
        );
        assert_eq!(resume_with_empty.absent_filtered, Vec::<usize>::new());
        // PostgreSQL likewise resumes an unchanged reconciled empty filtered subset.
        let pg_empty_sig = "0123456789abcdef";
        save_position(&dir, pg_group, &empty_ok_live, Some(42_000), Some(pg_empty_sig)).unwrap();
        assert!(!needs_fill(&dir, pg_group, &empty_ok_live, Some(42_000), Some(pg_empty_sig)));
        assert!(!needs_fresh_where_boundary(
            &dir,
            pg_group,
            &empty_ok_live,
            Some(42_000),
            Some(pg_empty_sig)
        ));
        // Changing the predicate on that empty subset still forces a fresh boundary!
        let changed_empty_src: Source = serde_json::from_value(json!({
            "url": "mysql://u@127.0.0.1:3306/app",
            "table": "empty_ok",
            "where": {"published": false},
        }))
        .unwrap();
        let mut changed_empty_live = empty_ok_live;
        changed_empty_live.rows_id = db.rows_id(&changed_empty_src);
        changed_empty_live.source = changed_empty_src;
        assert!(needs_fresh_where_boundary(&dir, group, &changed_empty_live, None, None));
        let changed_empty_plan =
            plan_mysql_start(true, true, &dir, group, &[changed_empty_live, sib_ok_live], |_| {
                Ok(true)
            })
            .unwrap();
        assert!(!changed_empty_plan.resume);

        let _ = fs::remove_dir_all(&dir);
    }
}
