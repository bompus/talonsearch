//! A source with a `query` that names the tables it reads in `follow`: what it needs of the database, and
//! how its index is kept equal to it.

use crate::config::{fail, Follow, Source};
use crate::db::{self, Database, LiveIndex};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use talonsearch_cdc_common::followed::{
    inner_query, lookup_for, names, rows_with_ids, Compare, Dialect, FollowedQuery, FollowedTable,
};
use talonsearch_cdc_common::is_connection_error;
use talonsearch_core::{DocMapper, DocRef};
use talonsearch_pg_cdc::wire as pg;

/// From here on, a search server feels slow to follow, and the database has work with each change.
const SLOW: Duration = Duration::from_millis(50);

impl Database {
    pub(crate) const fn dialect(&self) -> Dialect {
        match self {
            Self::Pg(_) => Dialect::Postgres,
            Self::Mysql(_) => Dialect::MySql,
        }
    }

    /// The tables in `follow`.
    pub(crate) fn followed(&self, src: &Source) -> io::Result<Vec<FollowedTable>> {
        let mut out: Vec<FollowedTable> = Vec::new();
        for (name, how) in src.follow.iter().flatten() {
            let (schema, table) = self.table_parts(name)?;
            if out.iter().any(|t| t.schema == schema && t.table == table) {
                return Err(fail(format!("`follow` names the table {name} twice")));
            }
            let (columns, lookup) = match how {
                Follow::Column(column) => (vec![column.clone()], None),
                Follow::Columns(columns) => (columns.clone(), None),
                Follow::Find(f) => (vec![f.column.clone()], Some(f.find.clone())),
            };
            out.push(FollowedTable { schema, table, columns, lookup });
        }
        Ok(out)
    }

    /// What must change before the tables of a query can be followed without missing anything.
    pub(crate) fn missing_for(&self, tables: &[FollowedTable]) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for FollowedTable { schema, table, columns: wanted, .. } in tables {
            let (s, t) = (db::quote_literal(schema), db::quote_literal(table));
            // Column, whether a deleted row tells its value, kind of the table, its name as it is, and the type
            // of the column with MySQL.
            let sql = match self {
                Self::Pg(_) => format!(
                    "SELECT a.attname, c.relreplident = 'f' OR EXISTS (SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid \
                     AND a.attnum = ANY(i.indkey) AND ((c.relreplident = 'd' AND i.indisprimary) OR (c.relreplident = 'i' AND i.indisreplident))), \
                     CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'partitioned table' WHEN 'f' THEN 'foreign table' ELSE 'view' END, \
                     n.nspname || '.' || c.relname \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                     WHERE n.nspname = {s} AND c.relname = {t}"
                ),
                Self::Mysql(_) => format!(
                    "SELECT c.COLUMN_NAME, 't', IF(t.TABLE_TYPE = 'BASE TABLE', 'table', 'view'), CONCAT(c.TABLE_SCHEMA, '.', c.TABLE_NAME), c.COLUMN_TYPE \
                     FROM INFORMATION_SCHEMA.COLUMNS c JOIN INFORMATION_SCHEMA.TABLES t \
                     ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
                     WHERE c.TABLE_SCHEMA = {s} AND c.TABLE_NAME = {t}"
                ),
            };
            let columns = self.rows(&sql)?;
            let at = |r: &db::Row, i: usize| r.get(i).cloned().flatten().unwrap_or_default();
            let Some(first) = columns.first() else {
                out.push(format!(
                    "`follow` names the table {schema}.{table}, which does not exist or cannot be read"
                ));
                continue;
            };
            let (kind, name) = (at(first, 2), at(first, 3));
            if kind != "table" {
                out.push(format!(
                    "{schema}.{table} is a {kind}, whose changes the database does not send under that name; name the tables behind it in `follow`"
                ));
                continue;
            }
            if name != format!("{schema}.{table}") {
                out.push(format!(
                    "`follow` names the table {schema}.{table}; write its name as the database does: {name}"
                ));
            }
            let is_it = |r: &db::Row, column: &String| match self {
                Self::Pg(_) => at(r, 0) == *column,
                Self::Mysql(_) => at(r, 0).eq_ignore_ascii_case(column),
            };
            for column in wanted {
                let Some(found) = columns.iter().find(|r| is_it(r, column)) else {
                    let have: Vec<String> = columns.iter().map(|r| at(r, 0)).collect();
                    out.push(format!(
                        "`follow` names the column `{column}` of {schema}.{table}, which has {}",
                        have.join(", ")
                    ));
                    continue;
                };
                let of_type = at(found, 4);
                if of_type.to_ascii_lowercase().starts_with("binary") {
                    out.push(format!(
                        "the column `{column}` of {schema}.{table} is {of_type}, whose values differ between a copy and a change; use a column of another type, such as varbinary or varchar"
                    ));
                }
                let no_identity = talonsearch_pg_cdc::no_identity(schema, table);
                if at(found, 1) != "t" && !out.contains(&no_identity) {
                    out.push(no_identity);
                }
            }
        }
        let settings = self.settings()?;
        let is = |name: &str, value: &str| {
            settings.get(name).is_some_and(|v| v.eq_ignore_ascii_case(value))
        };
        if let Self::Pg(_) = self {
            if !is("wal_level", "logical") {
                out.push("PostgreSQL must run with wal_level = logical: set it in postgresql.conf, or with ALTER SYSTEM SET wal_level = logical, and start the server again".to_owned());
            }
            return Ok(out);
        }
        if !is("log_bin", "ON") {
            out.push(
                "the server writes no binlog: start it with log_bin, and with a server_id"
                    .to_owned(),
            );
            return Ok(out);
        }
        for (name, value) in [("binlog_format", "ROW"), ("binlog_row_image", "FULL")] {
            if !is(name, value) {
                out.push(format!(
                    "{name} must be {value}: set it in the server's configuration file, and run SET GLOBAL {name} = '{value}'"
                ));
            }
        }
        // MariaDB has no such variable, and tells what is visible without it.
        if settings.contains_key("gtid_mode") && !is("gtid_mode", "ON") {
            out.push("MySQL must run with GTIDs, or it does not tell when others can see a change: set gtid_mode = ON and enforce_gtid_consistency = ON in the server's configuration file, and start it again. Or remove `follow` and set `every`, to read everything on a timer".to_owned());
        }
        out.extend(self.misses_others(&settings));
        Ok(out)
    }

    /// Fails when the server's binlog lacks the changes that it gets from others.
    pub(crate) fn require_all_changes(&self) -> io::Result<()> {
        self.misses_others(&self.settings()?).map_or(Ok(()), |why| Err(fail(why)))
    }

    fn misses_others(&self, settings: &BTreeMap<String, String>) -> Option<String> {
        let is = |name: &str, value: &str| {
            settings.get(name).is_some_and(|v| v.eq_ignore_ascii_case(value))
        };
        let own_only = is("log_slave_updates", "OFF") || is("log_replica_updates", "OFF");
        if !own_only {
            return None;
        }
        let why = "this server's binlog has only what is written here, not the changes that it gets from other servers: set log_slave_updates = ON in its configuration file and start it again, or follow the server that takes the writes";
        if is("wsrep_on", "ON") {
            return Some(why.to_owned());
        }
        let ask = |sql| self.rows(sql);
        if let Ok(rows) = ask("SHOW REPLICA STATUS").or_else(|_| ask("SHOW SLAVE STATUS")) {
            return (!rows.is_empty()).then(|| why.to_owned());
        }
        // MariaDB wants a right for this that following does not need. What anyone may see tells of a
        // server that runs as a replica, or did.
        let is_or_was = ask("SELECT 1 FROM INFORMATION_SCHEMA.GLOBAL_STATUS WHERE VARIABLE_NAME = 'SLAVE_RUNNING' AND VARIABLE_VALUE = 'ON' UNION SELECT 1 FROM DUAL WHERE @@global.gtid_slave_pos <> ''")
            .is_ok_and(|rows| !rows.is_empty());
        is_or_was.then(|| format!("{why}. If it no longer gets any, let the login see that: GRANT SLAVE MONITOR ON *.* TO the login of `url`"))
    }

    /// The settings of the server that following depends on, by name.
    fn settings(&self) -> io::Result<BTreeMap<String, String>> {
        let sql = match self {
            Self::Pg(_) => "SELECT name, setting FROM pg_settings WHERE name = 'wal_level'",
            Self::Mysql(_) => {
                "SHOW GLOBAL VARIABLES WHERE Variable_name IN ('log_bin', 'binlog_format', 'binlog_row_image', \
                 'gtid_mode', 'log_slave_updates', 'log_replica_updates', 'wsrep_on')"
            }
        };
        let pair = |row: db::Row| {
            let mut row = row.into_iter().flatten();
            Some((row.next()?.to_ascii_lowercase(), row.next()?))
        };
        Ok(self.rows(sql)?.into_iter().filter_map(pair).collect())
    }

    /// Rights that the login seems to lack. A right can come in ways that this does not see.
    fn missing_rights(&self, tables: &[FollowedTable]) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        match self {
            Self::Pg(c) => {
                let may = self.rows(
                    "SELECT rolreplication OR rolsuper OR EXISTS (SELECT 1 FROM pg_roles r WHERE r.rolname IN \
                     ('rds_replication', 'azure_pg_admin', 'cloudsqlsuperuser') AND pg_has_role(current_user, r.oid, 'member')) \
                     FROM pg_roles WHERE rolname = current_user",
                )?;
                let is_yes = |row: &db::Row| row.first().and_then(|v| v.as_deref()) == Some("t");
                let user = pg::quote_pg_ident(&c.user);
                if !may.first().is_some_and(is_yes) {
                    out.push(format!("the login may not follow changes. Run as an administrator: ALTER ROLE {user} REPLICATION"));
                }
                for FollowedTable { schema, table, .. } in tables {
                    let of = format!(
                        "WHERE schemaname = {} AND tablename = {}",
                        db::quote_literal(schema),
                        db::quote_literal(table)
                    );
                    let known = self.rows(&format!(
                        "SELECT pg_has_role(tableowner, 'member') OR EXISTS (SELECT 1 FROM pg_publication_tables {of}) FROM pg_tables {of}"
                    ))?;
                    if known.first().is_some_and(|row| !is_yes(row)) {
                        let name =
                            format!("{}.{}", pg::quote_pg_ident(schema), pg::quote_pg_ident(table));
                        out.push(format!("the login does not own {name}, so it cannot publish its changes. Run as the owner: CREATE PUBLICATION talonsearch FOR TABLE {name}; add the others to it with ALTER PUBLICATION talonsearch ADD TABLE"));
                    }
                }
            }
            Self::Mysql(c) => {
                let grants: Vec<String> =
                    self.rows("SHOW GRANTS")?.into_iter().flatten().flatten().collect();
                let everywhere = |g: &&String| g.to_ascii_uppercase().contains(" ON *.* TO ");
                let on_all: Vec<String> =
                    grants.iter().filter(everywhere).map(|g| g.to_ascii_uppercase()).collect();
                let has = |names: &[&str]| {
                    on_all.iter().any(|g| {
                        g.starts_with("GRANT ALL PRIVILEGES ")
                            || names.iter().any(|n| g.contains(n))
                    })
                };
                // The rights of a role are not listed.
                let has_role = grants.iter().any(|g| !g.to_ascii_uppercase().contains(" ON "));
                let has_both =
                    has(&["REPLICATION SLAVE"]) && has(&["REPLICATION CLIENT", "BINLOG MONITOR"]);
                if !has_role && !has_both {
                    out.push(format!("the login may not follow changes. Run as an administrator: GRANT REPLICATION SLAVE, REPLICATION CLIENT ON *.* TO the user {}", c.user));
                }
            }
        }
        Ok(out)
    }

    /// What a publication that someone made leaves out of the changes in `tables`.
    fn left_out(&self, src: &Source, tables: &[FollowedTable]) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        let Self::Pg(_) = self else { return Ok(out) };
        let publication = self.publication(src);
        let name = db::quote_literal(publication);
        let some = format!(
            "SELECT 1 FROM pg_publication WHERE pubname = {name} AND NOT (pubinsert AND pubupdate AND pubdelete AND pubtruncate)"
        );
        if !self.rows(&some)?.is_empty() {
            out.push(format!(
                "the publication {publication} leaves out some kinds of changes. Run as its owner: ALTER PUBLICATION {} SET (publish = 'insert, update, delete, truncate')",
                self.quote(publication)
            ));
        }
        // PostgreSQL before 15 has no such column.
        let filtered = self.rows(&format!(
            "SELECT n.nspname, c.relname FROM pg_publication_rel r JOIN pg_publication p ON p.oid = r.prpubid \
             JOIN pg_class c ON c.oid = r.prrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE p.pubname = {name} AND to_jsonb(r) ->> 'prqual' IS NOT NULL"
        ))?;
        for row in filtered {
            let [Some(schema), Some(table)] = &row[..] else { continue };
            if tables.iter().any(|t| t.schema == *schema && t.table == *table) {
                out.push(format!(
                    "the publication {publication} has only some rows of {schema}.{table}. Take the table out of it and put it back without WHERE"
                ));
            }
        }
        // PostgreSQL before 13 has no such column.
        let partitions = self.rows(&format!(
            "SELECT n.nspname, c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.relispartition AND EXISTS (SELECT 1 FROM pg_publication p WHERE p.pubname = {name} AND to_jsonb(p) ->> 'pubviaroot' = 'true')"
        ))?;
        for row in partitions {
            let [Some(schema), Some(table)] = &row[..] else { continue };
            if tables.iter().any(|t| t.schema == *schema && t.table == *table) {
                out.push(format!(
                    "{schema}.{table} is a partition, whose changes the publication {publication} sends under the name of the whole table. Run as its owner: ALTER PUBLICATION {} SET (publish_via_partition_root = false)",
                    self.quote(publication)
                ));
            }
        }
        Ok(out)
    }

    /// Fails when a query cannot be followed, with all that must change.
    pub(crate) fn require_for(&self, src: &Source) -> io::Result<()> {
        let tables = self.followed(src)?;
        let mut missing = self.missing_for(&tables)?;
        missing.extend(self.left_out(src, &tables)?);
        if missing.is_empty() {
            return Ok(());
        }
        Err(fail(missing.join("; ")))
    }

    /// What `talonsearch check` says about `follow`. `some` are documents of the query, and `all_took` is
    /// how long reading everything took.
    pub(crate) fn check_follow(
        &self,
        src: &Source,
        mapper: &Arc<DocMapper>,
        some: &[DocRef],
        all_took: Duration,
    ) -> io::Result<Value> {
        let tables = self.followed(src)?;
        let mut problems = self.missing_for(&tables)?;
        problems.extend(self.left_out(src, &tables)?);
        problems.extend(self.wrong_slot(src)?);
        let can_ask = problems.is_empty();
        problems.extend(self.missing_rights(&tables)?);
        let mut hints = Vec::new();
        let query = inner_query(src.query.as_deref().unwrap_or_default(), self.dialect());
        let named: Vec<String> = names(query).collect();
        for (schema, table) in self.list_tables()?.into_keys() {
            let is_followed = tables.iter().any(|t| t.schema == schema && t.table == table);
            if !is_followed && named.contains(&table.to_lowercase()) {
                hints.push(format!(
                    "the query seems to read {schema}.{table}, which `follow` does not name. Changes there are found only when everything is compared"
                ));
            }
        }
        if can_ask {
            self.check_lookups(&tables, &mut problems, &mut hints)?;
        }
        let mut out = json!({ "compared_every_seconds": src.compare_every()?.as_secs() });
        if let Some(one) = some.first().filter(|_| can_ask) {
            let read = |ids: &[DocRef]| {
                let sql = rows_with_ids(query, mapper.id_name(), ids, self.dialect());
                let only = Source { query: Some(sql), ..src.clone() };
                let mut found = Vec::new();
                let began = Instant::now();
                self.read_docs(&only, mapper, None, |d| {
                    found.push(d.id);
                    Ok(())
                })?;
                io::Result::Ok((began.elapsed(), found))
            };
            // Most of a quick one is the new connection, which `serve` keeps open.
            let (mut took, mut without) = (Duration::MAX, Duration::MAX);
            for _ in 0..3 {
                let began = Instant::now();
                self.rows("SELECT 1")?;
                let connect = began.elapsed();
                let (whole, found) = read(std::slice::from_ref(one))?;
                took = took.min(whole);
                without = without.min(whole.saturating_sub(connect));
                if found != [one.id] {
                    problems.push(format!(
                        "asked for only the document {}, the query returns {} rows; its column `{}` must be a plain column",
                        show(one), found.len(), mapper.id_name()
                    ));
                    break;
                }
            }
            let ms = |d: Duration| (d.as_secs_f64() * 10_000.0).round() / 10.0;
            out["one_document_ms"] = json!(ms(took));
            out["all_documents_ms"] = json!(ms(all_took));
            if without >= SLOW {
                hints.push(format!(
                    "reading one document takes the database {} ms, and it does that after each change. It can probably not look up only the rows of one ID in the query: join each table directly with GROUP BY, or use a subquery for each field, in place of WITH, DISTINCT, LIMIT, window functions and grouped subqueries in a join. Each followed column needs an index too",
                    ms(without)
                ));
            }
            if problems.is_empty() && !self.has_one_of(&tables, some) {
                problems.push(format!(
                    "no table in `follow` has the ID {} of the query in the column that it names, so changes would not find their documents; name the columns that hold `{}` as the query returns it",
                    show(one), mapper.id_name()
                ));
            }
        }
        out["problems"] = json!(problems);
        out["hints"] = json!(hints);
        Ok(out)
    }

    fn has_one_of(&self, tables: &[FollowedTable], ids: &[DocRef]) -> bool {
        for (t, column) in tables.iter().flat_map(|t| t.columns.iter().map(move |c| (t, c))) {
            if t.lookup.is_some() {
                continue;
            }
            let all = self.values(t, column);
            // The database refuses to compare some types, which cannot have the ID then.
            let sql = format!("{} LIMIT 1", rows_with_ids(&all, column, ids, self.dialect()));
            if self.rows(&sql).is_ok_and(|rows| !rows.is_empty()) {
                return true;
            }
        }
        false
    }
}

impl Database {
    fn values(&self, t: &FollowedTable, column: &str) -> String {
        format!(
            "SELECT {} FROM {}.{}",
            self.quote(column),
            self.quote(&t.schema),
            self.quote(&t.table)
        )
    }

    /// Runs each `find` as after a change of one row. Says what is wrong with it, and what is slow.
    fn check_lookups(
        &self,
        tables: &[FollowedTable],
        problems: &mut Vec<String>,
        hints: &mut Vec<String>,
    ) -> io::Result<()> {
        for t in tables {
            if t.asks_itself() {
                hints.push(format!(
                    "`find` of {}.{} reads that table itself, which does not tell what a row belonged to before a change. So everything is compared after each change or deletion there. If a column has the ID of the document, name it in place of `find`",
                    t.schema, t.table
                ));
            }
            let (Some(lookup), Some(column)) = (&t.lookup, t.columns.first()) else { continue };
            let one = self.rows(&format!("{} LIMIT 1", self.values(t, column)))?;
            // Without a row, whether the database takes the query at all.
            let key = one.into_iter().flatten().next().flatten().unwrap_or_else(|| "0".to_owned());
            let began = Instant::now();
            match self.rows(&lookup_for(lookup, &[&key], self.dialect())) {
                Err(e) => problems.push(format!("`find` of {}.{} fails: {e}", t.schema, t.table)),
                Ok(rows) => {
                    if rows.first().is_some_and(|row| row.len() != 1) {
                        problems.push(format!(
                            "`find` of {}.{} must return one column, the IDs of the documents",
                            t.schema, t.table
                        ));
                    }
                    if began.elapsed() >= SLOW {
                        hints.push(format!(
                            "`find` of {}.{} takes {} ms, and runs after each change there; an index on the columns that it compares makes it faster",
                            t.schema, t.table, began.elapsed().as_millis()
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

fn show(id: &DocRef) -> String {
    if id.key.is_empty() {
        id.id.to_string()
    } else {
        id.key.clone()
    }
}

/// The query of an index, for the program that follows its tables.
pub(crate) fn followed_query(
    db: &Database,
    l: &LiveIndex,
    data_dir: &std::path::Path,
    group: &str,
    oid: Option<u32>,
) -> io::Result<FollowedQuery> {
    let every = l.source.compare_every()?;
    // Also from before this program was started, or one that is started each day would never compare.
    let compared = std::fs::metadata(db::fill_file(data_dir, &l.name)).and_then(|m| m.modified());
    let age = compared.ok().and_then(|at| SystemTime::now().duration_since(at).ok());
    Ok(FollowedQuery {
        engine: Arc::clone(&l.engine),
        query: inner_query(l.source.query.as_deref().unwrap_or_default(), db.dialect()).to_owned(),
        dialect: db.dialect(),
        tables: db.followed(&l.source)?,
        compare: compare(db.clone(), l.clone(), data_dir.to_owned(), group.to_owned(), oid),
        compare_every: every,
        compare_in: every.saturating_sub(age.unwrap_or_default()),
    })
}

fn compare(
    db: Database,
    l: LiveIndex,
    data_dir: PathBuf,
    group: String,
    oid: Option<u32>,
) -> Compare {
    Box::new(move || {
        let run = || {
            let report = db::sync_index(&db, &l.source, &l.engine, true)?;
            db::save_position(&data_dir, &group, &l, oid)?;
            io::Result::Ok(report)
        };
        let res = run();
        // Until it succeeds, the index may lack what only a comparison finds.
        l.stale.store(res.is_err(), Ordering::Relaxed);
        match res {
            Ok(r) => {
                if r.written + r.deleted > 0 {
                    talonsearch_core::log!(
                        "talonsearch: `{}` compared with its query: {} written, {} unchanged, {} deleted",
                        l.name, r.written, r.unchanged, r.deleted
                    );
                }
                Ok(true)
            }
            Err(e) if db.is_retryable(&e) => Err(e),
            Err(e) => {
                talonsearch_core::log!(
                    "talonsearch: `{}` could not be compared with its query: {e}; trying again later",
                    l.name
                );
                Ok(false)
            }
        }
    })
}

impl Database {
    /// Whether the database is only away, which waiting can fix.
    pub(crate) fn is_retryable(&self, e: &io::Error) -> bool {
        match self {
            Self::Pg(_) => pg::is_retryable_stream_error(e),
            Self::Mysql(_) => is_connection_error(e),
        }
    }
}
