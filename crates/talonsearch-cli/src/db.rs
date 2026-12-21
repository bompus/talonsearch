//! Database access behind the config's `source`: reading rows, listing tables, following changes.

use crate::config::{fail, Mode, Source};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use talonsearch_cdc_common::{default_cdc_threads, Column, RowLayout, RowReader, TableMapping};
use talonsearch_core::mapping::xxh64;
use talonsearch_core::{DocInput, DocMapper, FilterSpec, SyncReport, TalonEngine};
use talonsearch_mysql_cdc::wire::{self as mysql, MysqlReplConfig, SslMode};
use talonsearch_mysql_cdc::MysqlCdcProcessor;
use talonsearch_pg_cdc::pgoutput::parse_lsn;
use talonsearch_pg_cdc::wire::{self as pg, PgReplConfig};
use talonsearch_pg_cdc::CdcProcessor;

const SYNC_BATCH: usize = 50_000;
/// MySQL error text when the server has deleted the binlog a checkpoint points into.
const MYSQL_BINLOG_GONE: &str = "1236";

type Row = Vec<Option<String>>;

pub(crate) enum Database {
    Pg(PgReplConfig),
    Mysql(MysqlReplConfig),
}

/// A column found by `list_tables`.
#[derive(Debug, Clone)]
pub(crate) struct TableColumn {
    pub name: String,
    pub kind: talonsearch_cdc_common::ColumnKind,
    pub primary_key: bool,
}

fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl Database {
    pub(crate) fn connect_info(url: &str) -> io::Result<Self> {
        if url.starts_with("postgres://") || url.starts_with("postgresql://") {
            let u = pg::parse_pg_url(url)?;
            let user = u.user.unwrap_or_else(|| "postgres".to_owned());
            return Ok(Self::Pg(PgReplConfig {
                host: u.host.unwrap_or_else(|| "127.0.0.1".to_owned()),
                port: u.port.unwrap_or(5432),
                database: u.database.unwrap_or_else(|| user.clone()),
                user,
                password: u.password,
                slot: String::new(),
                publication: String::new(),
                ssl_mode: u.ssl_mode.unwrap_or(SslMode::Prefer),
                ssl_root_cert: u.ssl_root_cert,
                create_slot: false,
                failover_slot: false,
                backfill: false,
                compact_every: Some(1_000),
                threads: default_cdc_threads(),
                max_commits: None,
                print_ready: false,
                reconnect_max_ms: 30_000,
                max_reconnects: None,
            }));
        }
        if url.starts_with("mysql://") || url.starts_with("mariadb://") {
            let u = mysql::parse_mysql_url(url)?;
            return Ok(Self::Mysql(MysqlReplConfig {
                host: u.host.unwrap_or_else(|| "127.0.0.1".to_owned()),
                port: u.port.unwrap_or(3306),
                user: u.user.unwrap_or_else(|| "root".to_owned()),
                password: u.password,
                database: u.database,
                server_id: 0,
                binlog_file: None,
                binlog_pos: None,
                ssl_mode: u.ssl_mode.unwrap_or(SslMode::Prefer),
                ssl_root_cert: u.ssl_root_cert,
                backfill: false,
                compact_every: Some(1_000),
                threads: default_cdc_threads(),
                max_commits: None,
                print_ready: false,
                reconnect_max_ms: 30_000,
                max_reconnects: None,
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

    fn rows(&self, sql: &str) -> io::Result<Vec<Row>> {
        let mut out = Vec::new();
        self.query(sql, |_, r| {
            out.push(r);
            Ok(())
        })?;
        Ok(out)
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

    /// Splits `schema.table`, filling in the connection's default schema.
    fn table_parts(&self, table: &str) -> io::Result<(String, String)> {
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

    fn quote(&self, name: &str) -> String {
        match self {
            Self::Pg(_) => pg::quote_pg_ident(name),
            Self::Mysql(_) => mysql::quote_mysql_ident(name),
        }
    }

    /// Reads documents from a source, stopping after `limit` when given.
    pub(crate) fn read_docs(
        &self,
        src: &Source,
        mapper: &Arc<DocMapper>,
        limit: Option<usize>,
        mut on_doc: impl FnMut(DocInput) -> io::Result<()>,
    ) -> io::Result<()> {
        let reader = RowReader::for_index(mapper, src.soft_delete.clone());
        let ignore_case = matches!(self, Self::Mysql(_));
        let label = src.describe();
        let sql = match (&src.query, &src.table) {
            (Some(q), _) => q.trim().trim_end_matches(';').to_owned(),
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
            on_doc(reader.read_doc(layout, cell)?)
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
                "SELECT c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME, c.DATA_TYPE, c.COLUMN_KEY = 'PRI' \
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
    // The first fill has nothing to protect, so it writes as it reads. Later ones wait until the
    // whole source has been read, so a failure leaves the last good copy in place.
    let id = if is_empty(eng) {
        eng.sync_begin(FilterSpec::default())?
    } else {
        eng.sync_begin_held(FilterSpec::default())?
    };
    let run = || {
        let mut batch: Vec<DocInput> = Vec::new();
        db.read_docs(src, eng.mapper(), None, |d| {
            batch.push(d);
            if batch.len() >= SYNC_BATCH {
                eng.sync_put(&id, std::mem::take(&mut batch))?;
            }
            Ok(())
        })?;
        eng.sync_put(&id, batch)?;
        eng.sync_commit(&id, allow_empty)
    };
    let res = run().inspect_err(|_| {
        let _ = eng.sync_abort(&id);
    });
    talonsearch_cdc_common::purge_allocator();
    res
}

/// One index kept in step with one table.
pub(crate) struct LiveIndex {
    pub name: String,
    pub source: Source,
    pub engine: Arc<TalonEngine>,
}

fn table_entry(db: &Database, l: &LiveIndex) -> io::Result<(TableMapping, Arc<TalonEngine>)> {
    let (schema, table) = db.table_parts(l.source.table.as_deref().unwrap_or_default())?;
    let m = TableMapping {
        schema,
        table,
        soft_delete_col: l.source.soft_delete.clone(),
        ..TableMapping::default()
    };
    Ok((m, Arc::clone(&l.engine)))
}

/// Marks an index whose first fill has not finished, so an interrupted one is not taken for whole.
fn filling_marker(data_dir: &Path, name: &str) -> PathBuf {
    data_dir.join(format!(".{name}.filling"))
}

fn needs_fill(data_dir: &Path, l: &LiveIndex) -> bool {
    is_empty(&l.engine) || filling_marker(data_dir, &l.name).exists()
}

fn fill(db: &Database, l: &LiveIndex, data_dir: &Path) -> io::Result<()> {
    let marker = filling_marker(data_dir, &l.name);
    fs::write(&marker, b"")?;
    let r = sync_index(db, &l.source, &l.engine, false)
        .map_err(|e| io::Error::new(e.kind(), format!("index `{}`: {e}", l.name)))?;
    eprintln!(
        "talonsearch: `{}` filled from {}: {} written, {} unchanged, {} deleted",
        l.name,
        l.source.describe(),
        r.written,
        r.unchanged,
        r.deleted
    );
    fs::remove_file(&marker)
}

fn is_empty(e: &TalonEngine) -> bool {
    e.meta().doc_count == 0 && e.l0_len() == 0
}

/// Fills indexes that need it, then follows the database until an error that retrying cannot fix.
/// `ready` runs once every index is filled.
pub(crate) fn follow(
    mut db: Database,
    group: &str,
    live: &[LiveIndex],
    data_dir: &Path,
    ready: impl FnOnce(),
) -> io::Result<()> {
    let first = live.first().ok_or_else(|| fail("no live tables"))?;
    let entries = live.iter().map(|l| table_entry(&db, l)).collect::<io::Result<Vec<_>>>()?;
    let url = first.source.resolved_url()?;
    for l in live {
        if l.source.resolved_url()? != url {
            return Err(fail(format!(
                "indexes `{}` and `{}` share a database and replication slot, so they need the same `url`; to use another login, give one of them its own `slot`",
                first.name, l.name
            )));
        }
    }
    for (i, (m, _)) in entries.iter().enumerate() {
        if let Some(j) =
            entries[..i].iter().position(|(o, _)| o.schema == m.schema && o.table == m.table)
        {
            return Err(fail(format!(
                "indexes `{}` and `{}` both follow table {}; give one of them its own `slot`, or set `every` on it",
                live[j].name, live[i].name, m.table
            )));
        }
    }
    let tables: Vec<(String, String)> =
        entries.iter().map(|(m, _)| (m.schema.clone(), m.table.clone())).collect();
    if let Database::Pg(cfg) = &mut db {
        cfg.slot = first.source.slot.clone().unwrap_or_else(|| "talonsearch".to_owned());
        cfg.publication =
            first.source.publication.clone().unwrap_or_else(|| "talonsearch".to_owned());
        pg::validate_pg_ident(&cfg.slot, "slot")?;
        pg::validate_pg_ident(&cfg.publication, "publication")?;
    }
    let key = format!("{:016x}", xxh64(group.as_bytes()));
    match &db {
        Database::Pg(cfg) => {
            // Named after the server too, since every server's slot has the same default name.
            let ckpt = data_dir.join(format!(".pg-{key}.checkpoint"));
            prepare_publication(&db, &cfg.publication, &tables)?;
            let saved = fs::read_to_string(&ckpt).ok().and_then(|t| parse_lsn(&t).ok());
            let resume = match (pg::slot_position(cfg)?, saved) {
                // The server is only ever told of positions already saved here. A slot further
                // ahead is a new one under the old name, and changes before it are lost.
                (Some(slot), Some(saved)) => slot <= saved,
                (Some(_), None) => false,
                (None, _) => {
                    let sql = format!(
                        "SELECT pg_create_logical_replication_slot({}, 'pgoutput')",
                        quote_literal(&cfg.slot)
                    );
                    db.setup(&sql).map_err(|e| {
                        fail(format!(
                            "cannot create replication slot {}: {e}. Live sync needs wal_level=logical and a role with REPLICATION; set `every` on the source to poll instead",
                            cfg.slot
                        ))
                    })?;
                    false
                }
            };
            if !resume && ckpt.exists() {
                fs::remove_file(&ckpt)?;
            }
            // Taken before the rows are read, so changes made meanwhile are replayed.
            let start = if resume { None } else { pg::slot_position(cfg)? };
            for l in live.iter().filter(|l| !resume || needs_fill(data_dir, l)) {
                fill(&db, l, data_dir)?;
            }
            let mut p = CdcProcessor::new_multi(entries, Some(ckpt))?;
            if let Some(lsn) = start {
                p.record_checkpoint(lsn)?;
            }
            ready();
            pg::run_replication_stream(cfg, &mut p)
        }
        Database::Mysql(cfg) => {
            let mut cfg = cfg.clone();
            // Replicas of one server must differ in ID, so derive it from this data directory.
            let seed = format!("{}:{group}:{}", data_dir.display(), std::process::id());
            cfg.server_id = 0x5400_0000 | (xxh64(seed.as_bytes()) as u32 & 0x00FF_FFFF);
            let ckpt = data_dir.join(format!(".mysql-{key}.checkpoint"));
            let mut ready = Some(ready);
            loop {
                let resume = ckpt.exists();
                // Read the position before the rows, so changes made meanwhile are replayed.
                let start = if resume { None } else { Some(mysql::current_position(&cfg)?) };
                for l in live.iter().filter(|l| !resume || needs_fill(data_dir, l)) {
                    fill(&db, l, data_dir)?;
                }
                if let Some(pos) = start {
                    talonsearch_mysql_cdc::write_checkpoint_atomic(&ckpt, &pos)?;
                }
                if let Some(f) = ready.take() {
                    f();
                }
                let mut p = MysqlCdcProcessor::new_multi(entries.clone(), Some(ckpt.clone()))?;
                match mysql::run_replication_stream(&cfg, &mut p) {
                    Err(e) if e.to_string().contains(MYSQL_BINLOG_GONE) => {
                        eprintln!(
                            "talonsearch: the server no longer has the binlog to resume from ({e}); reading the tables again"
                        );
                        fs::remove_file(&ckpt)?;
                    }
                    other => return other,
                }
            }
        }
    }
}

/// Makes sure the publication exists and covers every table.
fn prepare_publication(
    db: &Database,
    publication: &str,
    tables: &[(String, String)],
) -> io::Result<()> {
    let name = quote_literal(publication);
    let exists =
        !db.rows(&format!("SELECT 1 FROM pg_publication WHERE pubname = {name}"))?.is_empty();
    let covered: Vec<Row> = db.rows(&format!(
        "SELECT schemaname, tablename FROM pg_publication_tables WHERE pubname = {name}"
    ))?;
    let missing: Vec<String> = tables
        .iter()
        .filter(|(s, t)| {
            !covered.iter().any(|r| {
                r.first().and_then(|v| v.as_deref()) == Some(s)
                    && r.get(1).and_then(|v| v.as_deref()) == Some(t)
            })
        })
        .map(|(s, t)| format!("{}.{}", db.quote(s), db.quote(t)))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let verb = if exists { "ALTER" } else { "CREATE" };
    let clause = if exists { "ADD" } else { "FOR" };
    let sql = format!(
        "{verb} PUBLICATION {} {clause} TABLE {}",
        db.quote(publication),
        missing.join(", ")
    );
    db.setup(&sql)
        .map_err(|e| fail(format!("{e}. Run this as the table owner, then start again: {sql}")))
}

/// Groups live indexes that can share one replication connection.
pub(crate) fn group_key(src: &Source) -> io::Result<Option<String>> {
    if src.mode()? != Mode::Live {
        return Ok(None);
    }
    let db = Database::connect_info(&src.resolved_url()?)?;
    Ok(Some(format!("{}#{}", db.identity(), src.slot.as_deref().unwrap_or("talonsearch"))))
}
