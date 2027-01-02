//! A source with a `query` that names the tables it reads in `follow`: what it needs of the database, and
//! how its index is kept equal to it.

use crate::config::{fail, Mode, Source};
use crate::db::{self, Database, LiveIndex};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use talonsearch_cdc_common::followed::{
    names, rows_with_ids, Compare, Dialect, FollowedQuery, FollowedTable,
};
use talonsearch_cdc_common::{is_connection_error, Column};
use talonsearch_core::{DocMapper, DocRef};
use talonsearch_mysql_cdc::wire::quote_mysql_literal;
use talonsearch_pg_cdc::wire as pg;

/// From here on, a search server feels slow to follow, and the database has work with each change.
const SLOW: Duration = Duration::from_millis(50);

fn in_order(tables: &[FollowedTable]) -> Vec<(String, String)> {
    tables.iter().map(|t| (t.schema.clone(), t.table.clone())).collect()
}

pub(crate) fn where_id_uniqueness_problem_for_table(
    label: &str,
    id_col: &str,
    table_exists: bool,
    has_single_col_unique: bool,
    allow_absent: bool,
) -> Option<String> {
    if !table_exists && allow_absent {
        return None;
    }
    where_id_uniqueness_problem(label, id_col, has_single_col_unique)
}

pub(crate) fn pg_where_id_uniqueness_sql(schema: &str, table: &str, id_col: &str) -> String {
    format!(
        "SELECT 1 FROM pg_class c \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN pg_index i ON i.indrelid = c.oid \
         JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = i.indkey[0] AND NOT a.attisdropped \
         WHERE n.nspname = {} AND c.relname = {} \
           AND NOT (c.relkind = 'r' AND EXISTS (SELECT 1 FROM pg_inherits ih WHERE ih.inhparent = c.oid)) \
           AND i.indisunique AND i.indisvalid AND i.indisready AND i.indimmediate \
           AND i.indpred IS NULL AND i.indnkeyatts = 1 \
           AND a.attname = {} LIMIT 1",
        db::quote_literal(schema),
        db::quote_literal(table),
        db::quote_literal(id_col),
    )
}

pub(crate) fn mysql_where_id_uniqueness_sql(schema: &str, table: &str, id_col: &str) -> String {
    format!(
        "SELECT INDEX_NAME FROM INFORMATION_SCHEMA.STATISTICS \
         WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND NON_UNIQUE = 0 \
         GROUP BY INDEX_NAME \
         HAVING COUNT(*) = 1 \
           AND MAX(LOWER(COLUMN_NAME)) = LOWER({}) \
         LIMIT 1",
        quote_mysql_literal(schema),
        quote_mysql_literal(table),
        quote_mysql_literal(id_col),
    )
}

pub(crate) fn mysql_where_column_problems_from_rows(
    label: &str,
    id_col: &str,
    pred: &talonsearch_cdc_common::RowPredicate,
    mapped_cols: &[String],
    rows: &[db::Row],
) -> Vec<String> {
    let all_cols: Vec<&str> = pred.columns().collect();
    let value_cols: Vec<&str> = pred.value_columns().collect();
    let mut problems = Vec::new();
    for row in rows {
        let Some(col) = row.first().and_then(|v| v.as_deref()) else { continue };
        let is_id_col = col.eq_ignore_ascii_case(id_col);
        let is_where_col = all_cols.iter().any(|c| c.eq_ignore_ascii_case(col));
        let is_mapped_col = mapped_cols.iter().any(|c| c.eq_ignore_ascii_case(col));
        if !is_id_col {
            if let Some(col_type) = row.get(1).and_then(|v| v.as_deref()) {
                if talonsearch_mysql_cdc::is_unsupported_binlog_where_type(col_type) {
                    problems.push(
                        talonsearch_mysql_cdc::unsupported_where_binlog_type_error(
                            label, col, col_type,
                        )
                        .to_string(),
                    );
                    continue;
                }
            }
        }
        if !is_id_col && !is_where_col && !is_mapped_col {
            continue;
        }
        if is_id_col {
            if let Some(col_type) = row.get(1).and_then(|v| v.as_deref()) {
                let cs = row.get(2).and_then(|v| v.as_deref());
                if let Some(reason) =
                    talonsearch_mysql_cdc::unsupported_where_id_column(col_type, cs)
                {
                    problems.push(
                        talonsearch_mysql_cdc::unsupported_where_id_column_error(
                            label, col, col_type, reason,
                        )
                        .to_string(),
                    );
                }
            }
        }
        if let Some(extra) = row.get(3).and_then(|v| v.as_deref()) {
            if talonsearch_mysql_cdc::is_virtual_generated_extra(extra) {
                problems.push(
                    talonsearch_mysql_cdc::unsupported_where_virtual_generated_error(
                        label,
                        col,
                        is_where_col,
                    )
                    .to_string(),
                );
                continue;
            }
        }
        if !value_cols.iter().any(|c| c.eq_ignore_ascii_case(col)) {
            continue;
        }
        if let Some(col_type) = row.get(1).and_then(|v| v.as_deref()) {
            if let Some(reason) = talonsearch_mysql_cdc::unsupported_where_column_type(col_type) {
                problems.push(format!(
                    "{label}: `where.{col}` has unsupported MySQL {reason} `{col_type}`; `where` value predicates on live MySQL tables cannot use BINARY/VARBINARY/BLOB, ZEROFILL, FLOAT/DOUBLE/REAL, or YEAR columns (use `exists` only, or set `every` to poll instead)"
                ));
                continue;
            }
        }
        if let Some(cs) = row.get(2).and_then(|v| v.as_deref()) {
            if !talonsearch_mysql_cdc::is_supported_where_charset(cs) {
                problems.push(format!(
                    "{label}: `where.{col}` uses MySQL character set `{cs}`; `where` value predicates on live MySQL tables require UTF-8 or ASCII columns (utf8mb4, utf8mb3, utf8, or ascii), or set `every` to poll instead"
                ));
            }
        }
    }
    problems
}

pub(crate) fn mysql_where_fk_problems_from_rows(
    label: &str,
    id_col: &str,
    where_cols: &[&str],
    mapped_cols: &[&str],
    server_version: &str,
    rows: &[db::Row],
) -> Vec<String> {
    talonsearch_mysql_cdc::mysql_where_fk_problems(
        label,
        id_col,
        where_cols,
        mapped_cols,
        server_version,
        rows.iter().map(|row| {
            (
                row.first().and_then(|v| v.as_deref()).unwrap_or(""),
                row.get(1).and_then(|v| v.as_deref()).unwrap_or("foreign key"),
                row.get(2).and_then(|v| v.as_deref()).unwrap_or(""),
                row.get(3).and_then(|v| v.as_deref()).unwrap_or(""),
            )
        }),
    )
}

pub(crate) fn where_id_uniqueness_problem(
    label: &str,
    id_col: &str,
    has_single_col_unique: bool,
) -> Option<String> {
    if has_single_col_unique {
        return None;
    }
    Some(format!(
        "{label}: `where` requires a single-column PRIMARY KEY or UNIQUE index on `{id_col}` so excluded rows cannot share a document ID with matching rows (composite keys are not unique per document ID)"
    ))
}

/// See `Database::publishes`.
#[derive(Debug, Default)]
pub(crate) struct Publishes {
    /// Changes of a partition have to come under the name of the whole table.
    pub as_whole: bool,
    /// It leaves out kinds of changes or rows, of which PostgreSQL sends no sign.
    pub leaves_out: bool,
    /// Each table that is there, with its OID and whether the publication lacks it.
    pub found: Vec<((String, String), u32, bool)>,
    pub problems: Vec<String>,
}

impl Publishes {
    /// The OIDs of `tables`, with none for one that is not there.
    pub(crate) fn oids(&self, tables: &[(String, String)]) -> Vec<Option<u32>> {
        let oid_of = |t: &(String, String)| self.found.iter().find(|f| f.0 == *t).map(|f| f.1);
        tables.iter().map(oid_of).collect()
    }

    pub(crate) fn lacks(&self, table: &(String, String)) -> bool {
        self.found.iter().any(|(t, _, lacks)| t == table && *lacks)
    }

    pub(crate) fn require_right(&self) -> io::Result<()> {
        if self.problems.is_empty() {
            return Ok(());
        }
        Err(fail(self.problems.join("; ")))
    }
}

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
        for (name, column) in src.follow.iter().flatten() {
            let (schema, table) = self.table_parts(name)?;
            if out.iter().any(|t| t.schema == schema && t.table == table) {
                return Err(fail(format!("`follow` names the table {name} twice")));
            }
            out.push(FollowedTable { schema, table, column: column.clone() });
        }
        Ok(out)
    }

    /// What must change before the tables of a query can be followed without missing anything.
    pub(crate) fn missing_for(
        &self,
        tables: &[FollowedTable],
        publication: &str,
    ) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
        for followed @ FollowedTable { schema, table, column } in tables {
            let (s, t) = (self.literal(schema), self.literal(table));
            // Column, kind of the table, its name as it is, and the type of the column with MySQL.
            let sql = match self {
                Self::Pg(_) => format!(
                    "SELECT a.attname, \
                     CASE c.relkind WHEN 'r' THEN 'table' WHEN 'p' THEN 'table' WHEN 'f' THEN 'foreign table' ELSE 'view' END, \
                     n.nspname || '.' || c.relname \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                     WHERE n.nspname = {s} AND c.relname = {t}"
                ),
                Self::Mysql(_) => format!(
                    "SELECT c.COLUMN_NAME, IF(t.TABLE_TYPE = 'BASE TABLE', 'table', 'view'), CONCAT(c.TABLE_SCHEMA, '.', c.TABLE_NAME), c.COLUMN_TYPE \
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
            let (kind, name) = (at(first, 1), at(first, 2));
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
            let Some(found) = columns.iter().find(|r| is_it(r, column)) else {
                let have: Vec<String> = columns.iter().map(|r| at(r, 0)).collect();
                out.push(format!(
                    "`follow` names the column `{column}` of {schema}.{table}, which has {}",
                    have.join(", ")
                ));
                continue;
            };
            let of_type = at(found, 3);
            if of_type.to_ascii_lowercase().starts_with("binary") {
                out.push(format!(
                        "the column `{column}` of {schema}.{table} is {of_type}, whose values differ between a copy and a change; use a column of another type, such as varbinary or varchar"
                    ));
            }
            out.extend(self.without_identity(followed, publication)?);
        }
        out.extend(self.missing_server_settings(true)?);
        Ok(out)
    }

    /// Server-level settings that live change following depends on (`wal_level`, binlog format,
    /// GTIDs for `follow`, and replica/Galera binlog completeness).
    pub(crate) fn missing_server_settings(&self, has_follow: bool) -> io::Result<Vec<String>> {
        let mut out = Vec::new();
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
        if has_follow && settings.contains_key("gtid_mode") && !is("gtid_mode", "ON") {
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
        if !(is("log_slave_updates", "OFF") || is("log_replica_updates", "OFF")) {
            return None;
        }
        let ask = |sql| self.rows(sql);
        // On MariaDB, `SHOW SLAVE/REPLICA STATUS` only inspects the default connection; named
        // multi-source async replication channels require `SHOW ALL REPLICAS/SLAVES STATUS`.
        let status_rows = if wsrep_requires_log_slave_updates(settings) {
            None
        } else if is_mariadb(settings) {
            Some(ask("SHOW ALL REPLICAS STATUS").or_else(|_| ask("SHOW ALL SLAVES STATUS")))
        } else {
            Some(ask("SHOW REPLICA STATUS").or_else(|_| ask("SHOW SLAVE STATUS")))
        };
        let has_channels = status_rows.map(|res| res.map(|rows| !rows.is_empty()));
        let is_or_was = || {
            ask("SELECT 1 FROM INFORMATION_SCHEMA.GLOBAL_STATUS WHERE VARIABLE_NAME = 'SLAVE_RUNNING' AND VARIABLE_VALUE = 'ON' UNION SELECT 1 FROM DUAL WHERE @@global.gtid_slave_pos <> ''")
                .is_ok_and(|rows| !rows.is_empty())
        };
        misses_others_from(settings, has_channels, is_or_was)
    }

    /// The settings of the server that following depends on, by name.
    fn settings(&self) -> io::Result<BTreeMap<String, String>> {
        let sql = match self {
            Self::Pg(_) => "SELECT name, setting FROM pg_settings WHERE name = 'wal_level'",
            Self::Mysql(_) => {
                "SHOW GLOBAL VARIABLES WHERE Variable_name IN ('version', 'log_bin', 'binlog_format', 'binlog_row_image', \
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
    fn missing_rights(
        &self,
        src: &Source,
        tables: &[FollowedTable],
        published: &Publishes,
    ) -> io::Result<Vec<String>> {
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
                let names = in_order(tables);
                // One piece of advice at a time: a wrong setting comes first.
                let change = if published.problems.is_empty() {
                    self.publication_change(self.publication(src), &names, published.as_whole)?
                } else {
                    None
                };
                if let Some(change) = change {
                    let list: Vec<String> = change
                        .tables
                        .iter()
                        .map(|&i| {
                            let (s, t) = &names[i];
                            format!("({}, {})", db::quote_literal(s), db::quote_literal(t))
                        })
                        .collect();
                    let others = self.rows(&format!(
                        "SELECT string_agg(schemaname || '.' || tablename, ', ' ORDER BY 1) FROM pg_tables \
                         WHERE (schemaname, tablename) IN ({}) AND NOT pg_has_role(tableowner, 'member')",
                        list.join(", ")
                    ))?;
                    if let Some(others) = others.into_iter().flatten().flatten().next() {
                        out.push(format!(
                            "the login does not own {others}, so it cannot publish the changes. If the index followed them before, run `talonsearch sync` after this and before `talonsearch serve`. Run as the owner: {}",
                            change.sql
                        ));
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

    /// What is wrong with a publication for following `tables`, beside those that others follow with it.
    /// Looks only, so all is decided before anything is changed.
    pub(crate) fn publishes(
        &self,
        publication: &str,
        tables: &[(String, String)],
        beside: &[(String, String)],
    ) -> io::Result<Publishes> {
        let mut out = Publishes::default();
        let Self::Pg(_) = self else { return Ok(out) };
        let list: Vec<String> = tables
            .iter()
            .chain(beside)
            .map(|(s, t)| format!("({}, {})", db::quote_literal(s), db::quote_literal(t)))
            .collect();
        // Table, its OID, whether it has partitions, the table above it that is published or followed too, and
        // of the publication, if there is one: whether it uses the name of the whole table, leaves out kinds
        // of changes or rows of this table, or this table. PostgreSQL before 13 publishes no table with
        // partitions, and before 15 no part of the rows.
        let rows = self.rows(&format!(
            "WITH RECURSIVE t AS (SELECT c.oid, n.nspname, c.relname, c.relkind = 'p' AS is_whole, c.relispartition \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE (n.nspname, c.relname) IN ({list})), \
             up AS (SELECT t.oid, i.inhparent FROM t JOIN pg_inherits i ON i.inhrelid = t.oid WHERE t.relispartition \
             UNION ALL SELECT up.oid, i.inhparent FROM up JOIN pg_inherits i ON i.inhrelid = up.inhparent), \
             p AS (SELECT p.*, to_jsonb(p) ->> 'pubviaroot' = 'true' AS as_whole FROM pg_publication p WHERE p.pubname = {name}), \
             has AS (SELECT r.prrelid AS oid, to_jsonb(r) ->> 'prqual' IS NOT NULL AS in_part FROM p JOIN pg_publication_rel r ON r.prpubid = p.oid \
             UNION ALL SELECT c.oid, false FROM pg_publication_tables l JOIN pg_namespace n ON n.nspname = l.schemaname \
             JOIN pg_class c ON c.relnamespace = n.oid AND c.relname = l.tablename WHERE l.pubname = {name}) \
             SELECT t.nspname, t.relname, t.oid, t.is_whole, (SELECT max(n.nspname || '.' || w.relname) FROM up \
             JOIN pg_class w ON w.oid = up.inhparent JOIN pg_namespace n ON n.oid = w.relnamespace WHERE up.oid = t.oid \
             AND (p.puballtables OR w.oid IN (SELECT oid FROM t UNION ALL SELECT oid FROM has))), \
             p.as_whole, NOT (p.pubinsert AND p.pubupdate AND p.pubdelete AND p.pubtruncate), \
             EXISTS (SELECT 1 FROM has WHERE has.oid = t.oid AND has.in_part), \
             COALESCE(NOT p.puballtables AND t.oid NOT IN (SELECT oid FROM has), true) FROM t LEFT JOIN p ON true",
            list = list.join(", "),
            name = db::quote_literal(publication)
        ))?;
        let (mut whole, mut part) = (None, None);
        let (mut is_ours, mut is_wrong, mut is_partial) = (false, false, false);
        for row in rows {
            let [Some(schema), Some(table), Some(oid), is_whole, above, as_whole, some_kinds, some_rows, lacks] =
                &row[..]
            else {
                continue;
            };
            let [is_whole, some_kinds, some_rows, lacks] =
                [is_whole, some_kinds, some_rows, lacks].map(|v| v.as_deref() == Some("t"));
            let is_own = tables.iter().any(|(s, t)| s == schema && t == table);
            is_partial |= some_kinds;
            if let (true, Ok(oid)) = (is_own, oid.parse()) {
                out.found.push(((schema.clone(), table.clone()), oid, lacks));
            }
            if is_own && some_rows {
                out.leaves_out = true;
                out.problems.push(format!(
                    "the publication {publication} has only some rows of {schema}.{table}. Take the table out of it and put it back without WHERE"
                ));
            }
            is_wrong |=
                as_whole
                    .as_ref()
                    .is_some_and(|v| if v == "t" { above.is_some() } else { is_whole });
            is_ours |= is_own && (is_whole || above.is_some());
            if is_whole {
                whole = Some(format!("{schema}.{table}"));
            }
            if let Some(above) = above {
                part = Some((format!("{schema}.{table}"), above.clone()));
            }
        }
        if is_partial {
            out.leaves_out = true;
            out.problems.push(format!(
                "the publication {publication} leaves out some kinds of changes. Run as its owner: ALTER PUBLICATION {} SET (publish = 'insert, update, delete, truncate')",
                self.quote(publication)
            ));
        }
        out.as_whole = whole.is_some();
        let set = |table: &str| {
            format!(
                "Run as its owner: ALTER PUBLICATION {} SET (publish_via_partition_root = {}). Or, if others need it as it is, give {table} its own `publication` and `slot`",
                self.quote(publication),
                out.as_whole
            )
        };
        let problem = match (whole, part) {
            _ if !is_ours => None,
            (Some(whole), Some((part, above))) => Some(format!(
                "the publication {publication} can send changes either as those of a whole table, which {whole} needs, or as those of a partition, which {part} needs beside {above}. Give {part} its own `publication` and `slot`"
            )),
            _ if !is_wrong => None,
            (Some(whole), None) => Some(format!(
                "the publication {publication} sends the changes of {whole} under the names of its partitions. {}", set(&whole)
            )),
            (None, Some((part, above))) => Some(format!(
                "the publication {publication} sends the changes of {part}, a partition, under the name of {above}. {}", set(&part)
            )),
            (None, None) => None,
        };
        out.problems.extend(problem);
        Ok(out)
    }

    /// The table, and each of its partitions, that lacks the column, omits it because it is a
    /// generated column not published by `publication`, or whose deleted rows do not carry it.
    pub(crate) fn without_identity(
        &self,
        t: &FollowedTable,
        publication: &str,
    ) -> io::Result<Vec<String>> {
        let Self::Pg(_) = self else { return Ok(Vec::new()) };
        let gen_kind = "COALESCE(to_jsonb(a) ->> 'attgenerated', '')";
        let pub_stored = format!(
            "EXISTS (SELECT 1 FROM pg_publication p WHERE p.pubname = {} AND to_jsonb(p) ->> 'pubgencols' = 's')",
            db::quote_literal(publication)
        );
        let omitted_gen = format!("({gen_kind} <> '' AND NOT ({gen_kind} = 's' AND {pub_stored}))");
        let missing_ident = "c.relreplident <> 'f' AND NOT EXISTS (\
             SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid \
             AND ((c.relreplident = 'd' AND i.indisprimary AND i.indimmediate) OR (c.relreplident = 'i' AND i.indisreplident)) \
             AND EXISTS (SELECT 1 FROM unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord) WHERE k.attnum = a.attnum AND k.ord <= i.indnkeyatts))";
        let rows = self.rows(&format!(
            "WITH RECURSIVE t AS (SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {} AND c.relname = {} \
             UNION ALL SELECT i.inhrelid FROM t JOIN pg_inherits i ON i.inhparent = t.oid JOIN pg_class c ON c.oid = i.inhrelid AND c.relispartition) \
             SELECT n.nspname, c.relname, a.attnum IS NULL, CASE WHEN {omitted_gen} THEN {gen_kind} ELSE '' END, ({missing_ident}) \
             FROM t JOIN pg_class c ON c.oid = t.oid JOIN pg_namespace n ON n.oid = c.relnamespace \
             LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname::text = {}::text AND NOT a.attisdropped AND a.attnum > 0 \
             WHERE a.attnum IS NULL OR {omitted_gen} OR ({missing_ident}) \
             ORDER BY 1, 2",
            db::quote_literal(&t.schema),
            db::quote_literal(&t.table),
            db::quote_literal(&t.column)
        ))?;
        let mut problems = Vec::new();
        for row in rows {
            let [Some(schema), Some(table), missing_col, omitted, missing_id] = &row[..] else {
                continue;
            };
            if missing_col.as_deref() == Some("t") {
                problems.push(format!(
                    "{schema}.{table} has no column `{}` (required for the document ID)",
                    t.column
                ));
                continue;
            }
            match omitted.as_deref() {
                Some("v") => problems.push(format!(
                    "column `{}` of {schema}.{table} is a virtual generated column, which PostgreSQL logical replication does not publish; use a non-generated column",
                    t.column
                )),
                Some(kind) if !kind.is_empty() => problems.push(format!(
                    "column `{}` of {schema}.{table} is a generated column omitted by publication `{publication}`; use a non-generated column or on PostgreSQL 18+ run: ALTER PUBLICATION {} SET (publish_generated_columns = stored)",
                    t.column,
                    self.quote(publication)
                )),
                _ => {}
            }
            if missing_id.as_deref() == Some("t") {
                problems.push(talonsearch_pg_cdc::no_identity(schema, table));
            }
        }
        Ok(problems)
    }

    /// The tables whose changes a source needs.
    pub(crate) fn needs(&self, src: &Source) -> io::Result<Vec<(String, String)>> {
        if src.follow.is_some() {
            return Ok(in_order(&self.followed(src)?));
        }
        match (self.with_timer(src)?.mode()?, &src.table) {
            (Mode::Live, Some(table)) => Ok(vec![self.table_parts(table)?]),
            _ => Ok(Vec::new()),
        }
    }

    fn missing_for_source(
        &self,
        src: &Source,
        tables: &[FollowedTable],
    ) -> io::Result<Vec<String>> {
        let mut missing = self.missing_for(tables, self.publication(src))?;
        if let Some(name) = &src.table {
            let (schema, table) = self.table_parts(name)?;
            if !self.is_view(&schema, &table)? {
                missing.push(format!(
                    "`table` names {schema}.{table}, which is no view; a table is followed without `follow`"
                ));
            }
        }
        Ok(missing)
    }

    /// Queries `(attname, attnum, atttypid, atttypmod, enum_labels)` from `pg_attribute` /
    /// `pg_enum`, recursive `pg_class.relfilenode` and replica-identity (`relreplident` +
    /// `indisreplident` index OID) values across `table_oid` and all physical partitions via
    /// `pg_inherits`, and the OID(s) of qualifying immediate single-column unique ownership
    /// indexes on `id_col`, verifying every requested column exists, and returns their
    /// deterministic 16-hex signature.
    pub(crate) fn pg_where_signature(
        &self,
        table_label: &str,
        table_oid: u32,
        id_col: &str,
        where_cols: &[String],
    ) -> io::Result<String> {
        let list: Vec<String> = where_cols.iter().map(|c| db::quote_literal(c)).collect();
        let sql = format!(
            "WITH RECURSIVE tree(oid) AS (\
                SELECT {table_oid}::oid \
                UNION ALL \
                SELECT i.inhrelid FROM pg_inherits i JOIN tree t ON i.inhparent = t.oid\
             ), \
             files AS (\
                SELECT COALESCE(string_agg(c.oid::text || '=' || c.relfilenode::text, ',' ORDER BY c.oid), '') AS nodes \
                FROM pg_class c JOIN tree t ON t.oid = c.oid\
             ), \
             repl AS (\
                SELECT COALESCE(string_agg(\
                    c.oid::text || '=' || c.relreplident::text || ':' || \
                    COALESCE((SELECT i.indexrelid::text FROM pg_index i WHERE i.indrelid = c.oid AND i.indisreplident LIMIT 1), ''), \
                    ',' ORDER BY c.oid\
                ), '') AS ident \
                FROM pg_class c JOIN tree t ON t.oid = c.oid\
             ), \
             owner_idx AS (\
                SELECT COALESCE(string_agg(i.indexrelid::text, ',' ORDER BY i.indexrelid), '') AS oids \
                FROM pg_class c \
                JOIN pg_index i ON i.indrelid = c.oid \
                JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = i.indkey[0] AND NOT a.attisdropped \
                WHERE c.oid = {table_oid}::oid \
                  AND NOT (c.relkind = 'r' AND EXISTS (SELECT 1 FROM pg_inherits ih WHERE ih.inhparent = c.oid)) \
                  AND i.indisunique AND i.indisvalid AND i.indisready AND i.indimmediate \
                  AND i.indpred IS NULL AND i.indnkeyatts = 1 \
                  AND a.attname = {} \
             ) \
             SELECT a.attname, a.attnum::text, a.atttypid::text, a.atttypmod::text, \
             COALESCE((SELECT string_agg(e.oid::text || '=' || e.enumlabel, ',' ORDER BY e.enumsortorder) \
                       FROM pg_enum e WHERE e.enumtypid IN (a.atttypid, t.typbasetype, t.typelem)), ''), \
             files.nodes, \
             owner_idx.oids, \
             CASE WHEN COALESCE(to_jsonb(a) ->> 'attgenerated', '') <> '' \
                  THEN (to_jsonb(a) ->> 'attgenerated') || ':' || COALESCE(pg_get_expr(d.adbin, d.adrelid), '') \
                  ELSE '' END, \
             repl.ident \
             FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
             CROSS JOIN files CROSS JOIN owner_idx CROSS JOIN repl \
             WHERE a.attrelid = {table_oid} AND a.attnum > 0 AND NOT a.attisdropped \
             AND a.attname IN ({}) ORDER BY a.attname",
            db::quote_literal(id_col),
            list.join(", ")
        );
        let mut cols = Vec::with_capacity(where_cols.len());
        let mut relfilenodes = String::new();
        let mut owner_index_oids = String::new();
        let mut repl_ident = String::new();
        for row in self.rows(&sql)? {
            let (Some(name), Some(attnum), Some(typid), Some(typmod)) = (
                row.first().and_then(|v| v.as_deref()),
                row.get(1).and_then(|v| v.as_deref()).and_then(|s| s.parse::<i16>().ok()),
                row.get(2).and_then(|v| v.as_deref()).and_then(|s| s.parse::<u32>().ok()),
                row.get(3).and_then(|v| v.as_deref()).and_then(|s| s.parse::<i32>().ok()),
            ) else {
                continue;
            };
            let enum_labels = row.get(4).and_then(|v| v.as_deref()).unwrap_or_default().to_owned();
            if relfilenodes.is_empty() {
                row.get(5)
                    .and_then(|v| v.as_deref())
                    .unwrap_or_default()
                    .clone_into(&mut relfilenodes);
            }
            if owner_index_oids.is_empty() {
                row.get(6)
                    .and_then(|v| v.as_deref())
                    .unwrap_or_default()
                    .clone_into(&mut owner_index_oids);
            }
            let gen_expr = row.get(7).and_then(|v| v.as_deref()).unwrap_or_default().to_owned();
            if repl_ident.is_empty() {
                row.get(8)
                    .and_then(|v| v.as_deref())
                    .unwrap_or_default()
                    .clone_into(&mut repl_ident);
            }
            cols.push((name.to_owned(), attnum, typid, typmod, enum_labels, gen_expr));
        }
        db::pg_where_col_sig_checked(
            table_label,
            where_cols,
            &cols,
            &relfilenodes,
            &owner_index_oids,
            &repl_ident,
        )
    }

    /// Reads non-dropped column names for all PostgreSQL `tables` in a single query on the
    /// caller's session (avoiding per-table connection overhead during startup).
    pub(crate) fn pg_tables_columns(
        &self,
        tables: &[(String, String)],
    ) -> io::Result<BTreeMap<(String, String), Vec<String>>> {
        let mut out: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
        let Self::Pg(_) = self else { return Ok(out) };
        if tables.is_empty() {
            return Ok(out);
        }
        let list: Vec<String> = tables
            .iter()
            .map(|(s, t)| format!("({}, {})", db::quote_literal(s), db::quote_literal(t)))
            .collect();
        let sql = format!(
            "SELECT n.nspname, c.relname, a.attname \
             FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             WHERE (n.nspname, c.relname) IN ({}) ORDER BY 1, 2, a.attnum",
            list.join(", ")
        );
        for row in self.rows(&sql)? {
            let [Some(schema), Some(table), Some(col)] = &row[..] else { continue };
            out.entry((schema.clone(), table.clone())).or_default().push(col.clone());
        }
        Ok(out)
    }

    /// Returns `true` when MySQL/MariaDB reports `@@global.lower_case_table_names != 0` (reusing
    /// any active kept session on `self`), and `false` on `0` or PostgreSQL.
    pub(crate) fn mysql_case_insensitive_tables(&self) -> io::Result<bool> {
        let Self::Mysql(_) = self else { return Ok(false) };
        let val = self
            .rows("SELECT @@global.lower_case_table_names")?
            .into_iter()
            .flatten()
            .flatten()
            .next()
            .unwrap_or_default();
        Ok(val.trim().parse::<u32>().is_ok_and(|v| v != 0))
    }

    /// Rejects binary/blob/`BIT`/non-UTF-8 MySQL/MariaDB document-ID columns on filtered tables
    /// in the shared copy/check path (`every` polling, `check`, and manual `sync`) so lossy UTF-8
    /// decoding (`from_utf8_lossy`) cannot collide distinct raw byte keys.
    pub(crate) fn unsupported_mysql_where_copy_id(
        &self,
        src: &Source,
        id_col: &str,
    ) -> io::Result<Option<String>> {
        let Self::Mysql(_) = self else { return Ok(None) };
        if src.where_.is_none() {
            return Ok(None);
        }
        let Some(table_name) = &src.table else {
            return Ok(None);
        };
        let (schema, table) = self.table_parts(table_name)?;
        let sql = format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, CHARACTER_SET_NAME FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND LOWER(COLUMN_NAME) = LOWER({}) LIMIT 1",
            self.literal(&schema),
            self.literal(&table),
            self.literal(id_col),
        );
        let rows = self.rows(&sql)?;
        let Some(row) = rows.first() else { return Ok(None) };
        let col = row.first().and_then(|v| v.as_deref()).unwrap_or(id_col);
        let Some(col_type) = row.get(1).and_then(|v| v.as_deref()) else { return Ok(None) };
        let cs = row.get(2).and_then(|v| v.as_deref());
        let label = format!("{schema}.{table}");
        Ok(talonsearch_mysql_cdc::unsupported_mysql_lossless_id_column(col_type, cs).map(
            |reason| {
                talonsearch_mysql_cdc::unsupported_where_id_column_error(
                    &label, col, col_type, reason,
                )
                .to_string()
            },
        ))
    }

    /// Probes `{schema}.{table}` directly with `SELECT 1 FROM ... LIMIT 0` so revoking `SELECT`
    /// privilege (which hides rows from `INFORMATION_SCHEMA.TABLES`) propagates an access-denied
    /// error instead of falsely reporting the table absent and wiping a populated index. Only a
    /// confirmed MySQL/MariaDB `ER_NO_SUCH_TABLE` (`1146` / SQLSTATE `42S02`) error returns
    /// `Ok(false)`.
    pub(crate) fn mysql_table_exists(&self, schema: &str, table: &str) -> io::Result<bool> {
        let Self::Mysql(_) = self else { return Ok(true) };
        let sql = format!("SELECT 1 FROM {}.{} LIMIT 0", self.quote(schema), self.quote(table));
        match self.rows(&sql) {
            Ok(_) => Ok(true),
            Err(e) if talonsearch_mysql_cdc::is_mysql_no_such_table_error(&e) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Checks that a table with `source.where` has an immediate single-column `PRIMARY KEY` or
    /// `UNIQUE` index on the document ID column so excluded rows can never share a document ID
    /// with matching rows (for example, on a composite key `(id, locale)` or a deferred unique
    /// constraint).
    ///
    /// When `allow_absent_mysql_table` is `true` (resuming a MySQL follower from an existing
    /// binlog checkpoint), a table currently absent from `INFORMATION_SCHEMA.TABLES` (e.g.,
    /// renamed away while offline) is allowed so the follower can consume the saved DDL event and
    /// clear the moved-away index.
    pub(crate) fn non_unique_where_id(
        &self,
        src: &Source,
        id_col: &str,
        allow_absent_mysql_table: bool,
    ) -> io::Result<Option<String>> {
        if src.where_.is_none() {
            return Ok(None);
        }
        let Some(table_name) = &src.table else {
            return Ok(None);
        };
        let (schema, table) = self.table_parts(table_name)?;
        let label = format!("{schema}.{table}");
        if allow_absent_mysql_table
            && matches!(self, Self::Mysql(_))
            && !self.mysql_table_exists(&schema, &table)?
        {
            return Ok(where_id_uniqueness_problem_for_table(&label, id_col, false, false, true));
        }
        let has_unique = self.has_unique_id(&schema, &table, id_col)?;
        Ok(where_id_uniqueness_problem_for_table(&label, id_col, true, has_unique, false))
    }

    /// Why `where` cannot compare the value of a PostgreSQL column: it holds many, as an array of any type
    /// does, one of the database's own types or a domain too. `pg_kind` knows only the built-in types.
    pub(crate) fn pg_array_where_column(&self, src: &Source) -> io::Result<Option<String>> {
        let (Self::Pg(_), Some(pred), Some(name)) = (self, &src.where_, &src.table) else {
            return Ok(None);
        };
        let columns: Vec<String> = pred.value_columns().map(db::quote_literal).collect();
        if columns.is_empty() {
            return Ok(None);
        }
        let (schema, table) = self.table_parts(name)?;
        // A domain has the category of its type.
        let found = self.rows(&format!(
            "SELECT a.attname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
             JOIN pg_type t ON t.oid = a.atttypid \
             WHERE n.nspname = {} AND c.relname = {} AND a.attname IN ({}) AND t.typcategory = 'A' \
             ORDER BY a.attnum LIMIT 1",
            db::quote_literal(&schema),
            db::quote_literal(&table),
            columns.join(", ")
        ))?;
        Ok(found.first().and_then(|row| row.first()?.as_deref()).map(|column| {
            format!("{schema}.{table}: `where.{column}` only supports `exists` on JSON and array columns")
        }))
    }

    /// Reads column names and kinds for a table or view from catalog metadata, so empty tables
    /// still validate required fields, ID types, and `source.where` predicates.
    pub(crate) fn table_columns(&self, schema: &str, table: &str) -> io::Result<Vec<Column>> {
        match self {
            Self::Pg(_) => {
                let sql = format!(
                    "SELECT a.attname, a.atttypid::text \
                     FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
                     WHERE n.nspname = {} AND c.relname = {} ORDER BY a.attnum",
                    db::quote_literal(schema),
                    db::quote_literal(table)
                );
                let mut out = Vec::new();
                for row in self.rows(&sql)? {
                    let (Some(name), Some(oid)) = (
                        row.first().and_then(|v| v.as_deref()),
                        row.get(1).and_then(|v| v.as_deref()).and_then(|s| s.parse::<u32>().ok()),
                    ) else {
                        continue;
                    };
                    out.push(Column {
                        name: name.to_owned(),
                        kind: talonsearch_pg_cdc::pg_kind(oid),
                    });
                }
                Ok(out)
            }
            Self::Mysql(_) => {
                let sql = format!(
                    "SELECT COLUMN_NAME, COLUMN_TYPE FROM INFORMATION_SCHEMA.COLUMNS \
                     WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION",
                    self.literal(schema),
                    self.literal(table)
                );
                let mut out = Vec::new();
                for row in self.rows(&sql)? {
                    let (Some(name), Some(col_type)) = (
                        row.first().and_then(|v| v.as_deref()),
                        row.get(1).and_then(|v| v.as_deref()),
                    ) else {
                        continue;
                    };
                    out.push(Column {
                        name: name.to_owned(),
                        kind: talonsearch_mysql_cdc::mysql_kind_by_name(col_type),
                    });
                }
                Ok(out)
            }
        }
    }

    /// On MySQL/MariaDB, live `source.where` tables cannot use `VIRTUAL GENERATED` columns as
    /// predicate or mapped document columns (including `exists`), value predicates require UTF-8
    /// or ASCII character sets (`utf8mb4`, `utf8mb3`, `utf8`, or `ascii`) and cannot target
    /// `BINARY`/`VARBINARY`/`BLOB`, `ZEROFILL`, `FLOAT`/`DOUBLE`/`REAL`, or `YEAR` columns whose
    /// SQL text formatting can differ from binlog decoding, and affected servers reject foreign
    /// keys that mutate rows without binlog row events.
    pub(crate) fn unsupported_mysql_where_columns(
        &self,
        src: &Source,
        mapper: &DocMapper,
    ) -> io::Result<Vec<String>> {
        let Self::Mysql(_) = self else { return Ok(Vec::new()) };
        let Some(table_name) = &src.table else { return Ok(Vec::new()) };
        let Some(pred) = &src.where_ else { return self.virtual_soft_delete(src, table_name) };
        let all_cols: Vec<&str> = pred.columns().collect();
        let mut mapped_cols: Vec<String> =
            mapper.source_columns().into_iter().map(|(name, _)| name).collect();
        if let Some(sd) = &src.soft_delete {
            mapped_cols.push(sd.clone());
        }
        let (schema, table) = self.table_parts(table_name)?;
        let label = format!("{schema}.{table}");
        let sql = format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, CHARACTER_SET_NAME, EXTRA FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {}",
            self.literal(&schema),
            self.literal(&table)
        );
        let mut problems = mysql_where_column_problems_from_rows(
            &label,
            mapper.id_name(),
            pred,
            &mapped_cols,
            &self.rows(&sql)?,
        );
        problems.extend(self.silent_foreign_keys(
            &schema,
            &table,
            mapper,
            &all_cols,
            &mapped_cols,
        )?);
        Ok(problems)
    }

    /// Without its value in the binlog, a row that was marked as deleted would stay in the index.
    fn virtual_soft_delete(&self, src: &Source, table_name: &str) -> io::Result<Vec<String>> {
        let Some(column) = &src.soft_delete else { return Ok(Vec::new()) };
        let (schema, table) = self.table_parts(table_name)?;
        let rows = self.rows(&format!(
            "SELECT EXTRA FROM INFORMATION_SCHEMA.COLUMNS \
             WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND COLUMN_NAME = {}",
            self.literal(&schema),
            self.literal(&table),
            self.literal(column)
        ))?;
        let mut extras = rows.iter().flatten().flatten();
        if !extras.any(|extra| talonsearch_mysql_cdc::is_virtual_generated_extra(extra)) {
            return Ok(Vec::new());
        }
        let label = format!("{schema}.{table}");
        let e =
            talonsearch_mysql_cdc::unsupported_where_virtual_generated_error(&label, column, false);
        Ok(vec![e.to_string()])
    }

    /// The foreign keys by which MariaDB, or MySQL before 9.6, can change rows without a word in the binlog.
    fn silent_foreign_keys(
        &self,
        schema: &str,
        table: &str,
        mapper: &DocMapper,
        where_cols: &[&str],
        mapped_cols: &[String],
    ) -> io::Result<Vec<String>> {
        let fk_sql = format!(
            "SELECT kcu.COLUMN_NAME, rc.CONSTRAINT_NAME, rc.DELETE_RULE, rc.UPDATE_RULE \
             FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE kcu \
             JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS rc \
               ON rc.CONSTRAINT_SCHEMA = kcu.CONSTRAINT_SCHEMA \
              AND rc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME \
              AND rc.TABLE_NAME = kcu.TABLE_NAME \
             WHERE kcu.TABLE_SCHEMA = {} AND kcu.TABLE_NAME = {} \
               AND kcu.REFERENCED_TABLE_NAME IS NOT NULL \
               AND (UPPER(rc.DELETE_RULE) IN ('SET NULL', 'CASCADE', 'SET DEFAULT') \
                 OR UPPER(rc.UPDATE_RULE) IN ('SET NULL', 'CASCADE', 'SET DEFAULT'))",
            self.literal(schema),
            self.literal(table)
        );
        let fk_rows = self.rows(&fk_sql)?;
        if fk_rows.is_empty() {
            return Ok(Vec::new());
        }
        let server_version = self
            .rows("SELECT VERSION()")?
            .into_iter()
            .flatten()
            .flatten()
            .next()
            .unwrap_or_default();
        let mapped_refs: Vec<&str> = mapped_cols.iter().map(String::as_str).collect();
        Ok(mysql_where_fk_problems_from_rows(
            &format!("{schema}.{table}"),
            mapper.id_name(),
            where_cols,
            &mapped_refs,
            &server_version,
            &fk_rows,
        ))
    }

    /// Changes of a live table without `where` that the index can miss, or take for those of another row.
    /// Many tables never have such a change, so this is no reason to refuse them.
    pub(crate) fn can_miss(
        &self,
        src: &Source,
        mapper: &DocMapper,
        publication: &str,
    ) -> io::Result<Vec<String>> {
        let (Some(table_name), None) = (&src.table, &src.where_) else { return Ok(Vec::new()) };
        let (schema, table) = self.table_parts(table_name)?;
        let id = mapper.id_name();
        let mut out = Vec::new();
        if matches!(self, Self::Mysql(_)) {
            let mapped = mapper.source_columns().into_iter().map(|(name, _)| name);
            let mapped: Vec<String> = mapped.chain(src.soft_delete.clone()).collect();
            out.extend(self.silent_foreign_keys(&schema, &table, mapper, &[], &mapped)?);
            if !self.mysql_table_exists(&schema, &table)? {
                return Ok(out);
            }
        }
        let (label, column) = (format!("{schema}.{table}"), id.to_owned());
        if src.soft_delete.is_some() && !self.has_unique_id(&schema, &table, id)? {
            out.push(format!(
                "{label}: no PRIMARY KEY or UNIQUE index has `{id}` alone, so a deleted row with the ID of another one takes that out of the index too"
            ));
        }
        out.extend(self.without_identity(&FollowedTable { schema, table, column }, publication)?);
        Ok(out)
    }

    fn has_unique_id(&self, schema: &str, table: &str, id_col: &str) -> io::Result<bool> {
        let sql = match self {
            Self::Pg(_) => pg_where_id_uniqueness_sql(schema, table, id_col),
            Self::Mysql(_) => mysql_where_id_uniqueness_sql(schema, table, id_col),
        };
        Ok(!self.rows(&sql)?.is_empty())
    }

    /// Fails when a plain `table` source cannot be followed live, reporting all missing server
    /// settings, publication/slot issues, replica identity gaps on the document ID column, and
    /// replication rights up front during `talonsearch check`.
    pub(crate) fn check_live_table(
        &self,
        src: &Source,
        mapper: &DocMapper,
        published: &Publishes,
    ) -> io::Result<()> {
        let mut problems = self.missing_server_settings(false)?;
        problems.extend(published.problems.iter().cloned());
        problems.extend(self.wrong_slot(src)?);
        problems.extend(self.unsupported_mysql_where_columns(src, mapper)?);
        problems.extend(self.non_unique_where_id(src, mapper.id_name(), false)?);
        let tables: Vec<FollowedTable> = self
            .needs(src)?
            .into_iter()
            .map(|(schema, table)| FollowedTable {
                schema,
                table,
                column: mapper.id_name().to_owned(),
            })
            .collect();
        let publication = self.publication(src);
        for table in &tables {
            problems.extend(self.without_identity(table, publication)?);
        }
        problems.extend(self.missing_rights(src, &tables, published)?);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(fail(problems.join("; ")))
        }
    }

    /// Fails when a query cannot be followed, with all that must change.
    pub(crate) fn require_for(&self, src: &Source) -> io::Result<()> {
        let missing = self.missing_for_source(src, &self.followed(src)?)?;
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
        published: &Publishes,
    ) -> io::Result<Value> {
        let every = src.compare_every()?;
        let tables = self.followed(src)?;
        let mut problems = self.missing_for_source(src, &tables)?;
        problems.extend(published.problems.iter().cloned());
        problems.extend(self.wrong_slot(src)?);
        let can_ask = problems.is_empty();
        problems.extend(self.missing_rights(src, &tables, published)?);
        let mut hints = Vec::new();
        let query = self.query_of(src)?;
        let named: Vec<String> = names(&self.text_of(src)?).collect();
        for (schema, table) in self.list_tables()?.into_keys() {
            let is_followed = tables.iter().any(|t| t.schema == schema && t.table == table);
            if !is_followed && named.contains(&table.to_lowercase()) {
                hints.push(format!(
                    "{} seems to read {schema}.{table}, which `follow` does not name. Changes there are found when everything is compared, every {}s",
                    src.describe(),
                    every.as_secs()
                ));
            }
        }
        let mut out = json!({ "compared_every_seconds": every.as_secs() });
        if let Some(one) = some.first().filter(|_| can_ask) {
            let read = |ids: &[DocRef]| {
                let sql = rows_with_ids(&query, mapper.id_name(), ids, self.dialect());
                let only = Source { query: Some(sql), table: None, ..src.clone() };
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

    /// What tells the tables that a source reads: its query, or that of its view, if the login may see it.
    fn text_of(&self, src: &Source) -> io::Result<String> {
        let Some(view) = &src.table else { return self.query_of(src) };
        let (schema, table) = self.table_parts(view)?;
        let (s, t) = (self.literal(&schema), self.literal(&table));
        let sql = match self {
            Self::Pg(_) => format!(
                "SELECT pg_get_viewdef(c.oid) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND c.relname = {t}"
            ),
            Self::Mysql(_) => format!(
                "SELECT VIEW_DEFINITION FROM INFORMATION_SCHEMA.VIEWS WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}"
            ),
        };
        Ok(self.rows(&sql)?.into_iter().flatten().flatten().next().unwrap_or_default())
    }

    fn has_one_of(&self, tables: &[FollowedTable], ids: &[DocRef]) -> bool {
        for t in tables {
            let all = format!(
                "SELECT {} FROM {}.{}",
                self.quote(&t.column),
                self.quote(&t.schema),
                self.quote(&t.table)
            );
            // The database refuses to compare some types, which cannot have the ID then.
            let sql = format!("{} LIMIT 1", rows_with_ids(&all, &t.column, ids, self.dialect()));
            if self.rows(&sql).is_ok_and(|rows| !rows.is_empty()) {
                return true;
            }
        }
        false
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
    let (of, source, mapper) = (db.clone(), l.source.clone(), Arc::clone(l.engine()?.mapper()));
    let skipped = l.skipped.clone();
    let read = move |on_doc: &mut db::OnDoc<'_>| of.read_all(&source, &mapper, &skipped, on_doc);
    let compare_in = if db::has_comparison_stale(data_dir, &l.name, &l.rows_id) {
        Duration::ZERO
    } else {
        every.saturating_sub(age.unwrap_or_default())
    };
    Ok(FollowedQuery {
        engine: Arc::clone(l.engine()?),
        query: db.query_of(&l.source)?,
        dialect: db.dialect(),
        tables: db.followed(&l.source)?,
        compare: compare(db.clone(), l.clone(), data_dir.to_owned(), group.to_owned(), oid, read),
        compare_every: every,
        compare_in,
        skipped: l.skipped.clone(),
    })
}

fn compare(
    db: Database,
    l: LiveIndex,
    data_dir: PathBuf,
    group: String,
    oid: Option<u32>,
    read: impl Fn(&mut db::OnDoc<'_>) -> io::Result<()> + Send + Sync + 'static,
) -> Compare {
    Arc::new(move |gate| {
        let run = |engine| db::sync_rows(engine, &l.rows_id, true, gate, &read);
        let res = l.engine().and_then(|engine| run(engine)).and_then(|report| {
            gate.pass(|| db::save_position(&data_dir, &group, &l, oid, None))?;
            Ok(report)
        });
        // Until it succeeds, the index may lack what only a comparison finds.
        gate.pass(|| {
            if res.is_ok() {
                let _ = db::clear_comparison_stale_file(&data_dir, &l.name);
                l.publish_comparison_health(true);
            } else {
                if let Err(e) = db::mark_comparison_stale_file(&data_dir, &l.name, &l.rows_id) {
                    talonsearch_core::log!(
                        "talonsearch: could not save that `{}` has to be compared with its query: {e}; \
                         after a restart it waits for its usual time",
                        l.name
                    );
                }
                l.publish_comparison_health(false);
            }
            Ok(())
        })?;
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

/// MariaDB reports `"MariaDB"` in `version` and has no MySQL `gtid_mode` variable.
fn is_mariadb(settings: &BTreeMap<String, String>) -> bool {
    !settings.contains_key("gtid_mode")
        && settings.get("version").is_some_and(|v| v.to_ascii_lowercase().contains("mariadb"))
}

/// MariaDB Galera (`wsrep_on = ON`, `log_bin = ON`) sets `OPTION_BIN_LOG` on wsrep applier threads
/// regardless of `log_slave_updates`, so replicated Galera writesets are already written into the
/// local binlog (async replica threads on MariaDB still need `log_slave_updates = ON` and are
/// checked separately). MySQL and Percona XtraDB Cluster require `log_slave_updates = ON` for
/// wsrep writesets.
fn wsrep_requires_log_slave_updates(settings: &BTreeMap<String, String>) -> bool {
    settings.get("wsrep_on").is_some_and(|v| v.eq_ignore_ascii_case("ON")) && !is_mariadb(settings)
}

/// Evaluates whether a server with `log_slave_updates = OFF` / `log_replica_updates = OFF` can miss
/// replicated changes.
///
/// `has_channels` is `None` when `wsrep_requires_log_slave_updates` already failed, `Some(Ok(bool))`
/// when `SHOW [ALL] REPLICAS/SLAVES STATUS` succeeded, and `Some(Err(_))` when inspection was denied.
fn misses_others_from<E>(
    settings: &BTreeMap<String, String>,
    has_channels: Option<Result<bool, E>>,
    is_or_was: impl FnOnce() -> bool,
) -> Option<String> {
    let is =
        |name: &str, value: &str| settings.get(name).is_some_and(|v| v.eq_ignore_ascii_case(value));
    if !(is("log_slave_updates", "OFF") || is("log_replica_updates", "OFF")) {
        return None;
    }
    let why = "this server's binlog has only what is written here, not the changes that it gets from other servers: set log_slave_updates = ON in its configuration file and start it again, or follow the server that takes the writes";
    if wsrep_requires_log_slave_updates(settings) {
        return Some(why.to_owned());
    }
    if let Some(Ok(found)) = has_channels {
        return found.then(|| why.to_owned());
    }
    if is("wsrep_on", "ON") {
        // On MariaDB Galera, only grant the exemption when all-channel inspection confirmed no
        // async replication channels (including stopped, never-started ones) are configured.
        return Some(format!(
            "{why}. On MariaDB Galera without async replication channels, let the login confirm none are configured: GRANT SLAVE MONITOR ON *.* TO the login of `url`"
        ));
    }
    // MariaDB wants a right for this that following does not need. What anyone may see tells of a
    // server that runs as a replica, or did.
    is_or_was().then(|| format!("{why}. If it no longer gets any, let the login see that: GRANT SLAVE MONITOR ON *.* TO the login of `url`"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Mutex};
    use talonsearch_cdc_common::followed::{Gate, OnRow, ReadRows};
    use talonsearch_cdc_common::ops::Targets;
    use talonsearch_core::{DocInput, FilterSpec, TalonEngine};

    struct NoRows;

    impl ReadRows for NoRows {
        fn wait_until_visible(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn rows(&mut self, _: &str, _: &mut OnRow<'_>) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Pause {
        BeforeIt,
        WithoutRows,
        AfterTheLastRow,
    }

    #[test]
    fn a_comparison_changes_nothing_once_its_session_has_ended() {
        let doc = |id, title: &str| DocInput { id, title: title.into(), ..DocInput::default() };
        for pause in [Pause::BeforeIt, Pause::WithoutRows, Pause::AfterTheLastRow] {
            let name = format!("talon_cli_ended_{pause:?}_{}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&dir);
            let schema = serde_json::from_value(json!({})).unwrap();
            let engine = Arc::new(TalonEngine::create_empty(&dir.join("p"), schema).unwrap());
            engine.upsert(vec![doc(1, "one"), doc(2, "two")]).unwrap();
            let source = json!({ "url": "mysql://u@127.0.0.1:1/d", "query": "SELECT 1", "follow": { "t": "id" } });
            let l = LiveIndex {
                name: "p".into(),
                source: serde_json::from_value(source).unwrap(),
                engine: Arc::new(std::sync::OnceLock::from(Arc::clone(&engine))),
                rows_id: "rows".into(),
                publication: String::new(),
                stale: Arc::new(AtomicBool::new(false)),
                stream_stale: Arc::new(AtomicBool::new(false)),
                comparison_stale: Arc::new(AtomicBool::new(false)),
                skipped: talonsearch_cdc_common::SkippedRows::default(),
            };
            let fill = db::fill_file(&dir, "p");
            std::fs::write(&fill, "of the next session").unwrap();

            // Each stop says that it is there, and waits for a word to go on.
            let (there, is_there) = mpsc::channel();
            let (go, goes) = mpsc::channel::<()>();
            let goes = Mutex::new(goes);
            let stop = Arc::new(move |at| {
                if at == pause {
                    there.send(()).unwrap();
                    goes.lock().unwrap().recv().unwrap();
                }
            });
            let in_read = Arc::clone(&stop);
            let read = move |on_doc: &mut db::OnDoc<'_>| {
                in_read(Pause::WithoutRows);
                if pause == Pause::AfterTheLastRow {
                    on_doc(DocInput { id: 3, ..DocInput::default() })?;
                }
                in_read(Pause::AfterTheLastRow);
                Ok(())
            };
            let db = Database::connect_info("mysql://u@127.0.0.1:1/d").unwrap();
            let inner = compare(db, l.clone(), dir.clone(), "group".into(), None, read);
            let (ended, has_ended) = mpsc::channel();
            let mut targets = Targets::new(Vec::new());
            targets.follow_query(FollowedQuery {
                engine: Arc::clone(&engine),
                query: String::new(),
                dialect: Dialect::MySql,
                tables: Vec::new(),
                compare: Arc::new(move |gate: &Gate| {
                    stop(Pause::BeforeIt);
                    let res = inner(gate);
                    ended.send(()).unwrap();
                    res
                }),
                compare_every: Duration::from_secs(3600),
                compare_in: Duration::ZERO,
                skipped: talonsearch_cdc_common::SkippedRows::default(),
            });
            targets.read_followed(&mut NoRows).unwrap();
            is_there.recv().unwrap();
            // This does not wait for the database, which has not answered.
            drop(targets);

            let next = engine.sync_begin_held(FilterSpec::default()).unwrap();
            go.send(()).unwrap();
            has_ended.recv().unwrap();
            let titles = || [1, 2, 3, 4].map(|id| engine.get_doc(id).unwrap().map(|d| d.title));
            let had = [Some("one".to_owned()), Some("two".to_owned()), None, None];
            assert_eq!(titles(), had, "{pause:?}");
            assert_eq!(std::fs::read_to_string(&fill).unwrap(), "of the next session");
            assert!(!engine.is_complete("rows") && !l.stale.load(Ordering::Relaxed));
            engine.sync_put(&next, vec![doc(1, "one"), doc(4, "four")]).unwrap();
            engine.sync_commit(&next, false).unwrap();
            assert_eq!(
                titles(),
                [Some("one".into()), None, None, Some("four".into())],
                "{pause:?}"
            );
            drop((l, engine));
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn mariadb_galera_does_not_require_log_slave_updates_while_percona_does() {
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
        };
        let mariadb_galera = map(&[
            ("version", "13.0.2-MariaDB"),
            ("log_bin", "ON"),
            ("log_slave_updates", "OFF"),
            ("wsrep_on", "ON"),
        ]);
        assert!(is_mariadb(&mariadb_galera));
        assert!(!wsrep_requires_log_slave_updates(&mariadb_galera));

        let percona_galera = map(&[
            ("version", "8.0.36-28.1"),
            ("gtid_mode", "ON"),
            ("log_bin", "ON"),
            ("log_slave_updates", "OFF"),
            ("wsrep_on", "ON"),
        ]);
        assert!(!is_mariadb(&percona_galera));
        assert!(wsrep_requires_log_slave_updates(&percona_galera));

        let unknown_galera = map(&[("wsrep_on", "ON"), ("log_slave_updates", "OFF")]);
        assert!(!is_mariadb(&unknown_galera));
        assert!(wsrep_requires_log_slave_updates(&unknown_galera));

        let standalone_mysql = map(&[
            ("version", "8.4.0"),
            ("gtid_mode", "ON"),
            ("wsrep_on", "OFF"),
            ("log_slave_updates", "OFF"),
        ]);
        assert!(!wsrep_requires_log_slave_updates(&standalone_mysql));

        // Confirmed channel-free MariaDB Galera node is accepted.
        assert_eq!(misses_others_from::<()>(&mariadb_galera, Some(Ok(false)), || false), None);
        // Configured async channel (started or stopped) on MariaDB Galera is refused.
        assert!(misses_others_from::<()>(&mariadb_galera, Some(Ok(true)), || false).is_some());
        // Denied all-channel inspection on MariaDB Galera is refused even when SLAVE_RUNNING is
        // OFF and gtid_slave_pos is empty (e.g., configured, never-started async channel).
        let denied = misses_others_from(&mariadb_galera, Some(Err(())), || false)
            .expect("Galera without monitoring rights must be refused");
        assert!(denied.contains("GRANT SLAVE MONITOR ON *.*"), "{denied}");
        // Non-Galera MariaDB still falls back to SLAVE_RUNNING / gtid_slave_pos when denied.
        let standalone_mariadb = map(&[
            ("version", "11.8.6-MariaDB"),
            ("log_bin", "ON"),
            ("log_slave_updates", "OFF"),
            ("wsrep_on", "OFF"),
        ]);
        assert_eq!(misses_others_from(&standalone_mariadb, Some(Err(())), || false), None);
        assert!(misses_others_from(&standalone_mariadb, Some(Err(())), || true).is_some());
    }

    #[test]
    fn check_live_table_validates_pg_replica_identity_on_mapped_id_column() {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let write_row = |s: &mut std::net::TcpStream, cols: &[&str]| {
            let mut body = (cols.len() as u16).to_be_bytes().to_vec();
            for col in cols {
                body.extend_from_slice(&(col.len() as i32).to_be_bytes());
                body.extend_from_slice(col.as_bytes());
            }
            s.write_all(b"D").unwrap();
            s.write_all(&((body.len() + 4) as u32).to_be_bytes()).unwrap();
            s.write_all(&body).unwrap();
        };

        let run_check = |identity_rows: &'static [(
            &'static str,
            &'static str,
            &'static str,
            &'static str,
            &'static str,
        )]| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&seen);
            let server = std::thread::spawn(move || {
                for mut s in listener.incoming().map(Result::unwrap) {
                    let mut len_buf = [0u8; 4];
                    if s.read_exact(&mut len_buf).is_err() {
                        break;
                    }
                    s.read_exact(&mut vec![0u8; (u32::from_be_bytes(len_buf) as usize) - 4])
                        .unwrap();
                    s.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I").unwrap();
                    let (mut hdr, mut parsed_sql) = ([0u8; 5], String::new());
                    while s.read_exact(&mut hdr).is_ok() {
                        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                        let mut body = vec![0u8; len.saturating_sub(4)];
                        s.read_exact(&mut body).unwrap();
                        match hdr[0] {
                            b'X' => break,
                            b'Q' => s.write_all(b"Z\0\0\0\x05I").unwrap(),
                            b'P' => {
                                let rest = body.strip_prefix(&[0]).unwrap_or(&body);
                                let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                                parsed_sql = String::from_utf8_lossy(&rest[..end]).into_owned();
                            }
                            b'S' => {
                                let sql = std::mem::take(&mut parsed_sql);
                                if sql == "SELECT '__done__'" {
                                    s.write_all(b"Z\0\0\0\x05I").unwrap();
                                    return;
                                }
                                log.lock().unwrap().push(sql.clone());
                                if sql.contains("pg_settings") {
                                    write_row(&mut s, &["wal_level", "logical"]);
                                } else if sql.contains("relreplident") {
                                    for &(sc, tb, missing_col, omitted_gen, missing_id) in
                                        identity_rows
                                    {
                                        write_row(
                                            &mut s,
                                            &[sc, tb, missing_col, omitted_gen, missing_id],
                                        );
                                    }
                                } else if sql.contains("pg_roles") {
                                    write_row(&mut s, &["t"]);
                                } else if sql.contains("pg_publication_tables") {
                                    write_row(&mut s, &["public", "items"]);
                                } else if sql.contains("pg_publication") {
                                    write_row(&mut s, &["1"]);
                                }
                                s.write_all(b"Z\0\0\0\x05I").unwrap();
                            }
                            _ => {}
                        }
                    }
                }
            });

            let url = format!("postgres://repl@127.0.0.1:{port}/app?sslmode=disable");
            let db = Database::connect_info(&url).unwrap();
            let src: Source =
                serde_json::from_value(json!({ "url": url, "table": "items" })).unwrap();
            let schema: talonsearch_core::IndexSchema =
                serde_json::from_value(json!({ "fields": { "slug": "id" } })).unwrap();
            let res = db.check_live_table(&src, &DocMapper::new(&schema), &Publishes::default());
            let _ = db.rows("SELECT '__done__'");
            server.join().unwrap();
            let queries = seen.lock().unwrap().clone();
            (res, queries)
        };

        let (err, queries) = run_check(&[("public", "items", "f", "", "t")]);
        assert!(err
            .unwrap_err()
            .to_string()
            .contains(r#"ALTER TABLE "public"."items" REPLICA IDENTITY FULL"#));
        let id_sql = queries.iter().find(|q| q.contains("relreplident")).unwrap();
        assert!(
            id_sql.contains("LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attname::text = 'slug'::text AND NOT a.attisdropped AND a.attnum > 0"),
            "{id_sql}"
        );
        assert!(
            id_sql.contains("c.relreplident = 'd' AND i.indisprimary AND i.indimmediate"),
            "{id_sql}"
        );
        assert!(id_sql.contains("unnest(i.indkey) WITH ORDINALITY AS k(attnum, ord) WHERE k.attnum = a.attnum AND k.ord <= i.indnkeyatts"), "{id_sql}");
        assert!(id_sql.contains("to_jsonb(a) ->> 'attgenerated'"), "{id_sql}");
        assert!(id_sql.contains("to_jsonb(p) ->> 'pubgencols' = 's'"), "{id_sql}");

        // Empty table missing the mapped ID column is reported even under REPLICA IDENTITY FULL.
        let (missing_err, _) = run_check(&[("public", "items", "t", "", "f")]);
        let missing_msg = missing_err.unwrap_err().to_string();
        assert!(missing_msg.contains("public.items has no column `slug`"), "{missing_msg}");
        assert!(!missing_msg.contains("REPLICA IDENTITY FULL"), "{missing_msg}");

        // Generated ID column omitted by publication is reported with a clear diagnostic.
        let (gen_err, _) = run_check(&[("public", "items", "f", "s", "f")]);
        let gen_msg = gen_err.unwrap_err().to_string();
        assert!(
            gen_msg.contains(
                "column `slug` of public.items is a generated column omitted by publication"
            ),
            "{gen_msg}"
        );
        assert!(gen_msg.contains("publish_generated_columns = stored"), "{gen_msg}");

        let (virt_err, _) = run_check(&[("public", "items", "f", "v", "f")]);
        let virt_msg = virt_err.unwrap_err().to_string();
        assert!(virt_msg.contains("virtual generated column"), "{virt_msg}");

        assert!(run_check(&[]).0.is_ok());

        // Single-column immediate uniqueness validation for `source.where` rejects composite keys
        // and deferred constraints (`indimmediate`), and permits an absent/renamed MySQL table
        // ONLY when resuming from a saved binlog checkpoint.
        assert!(where_id_uniqueness_problem("public.items", "id", true).is_none());
        let uniq_err = where_id_uniqueness_problem("public.items", "id", false).unwrap();
        assert!(
            uniq_err.contains("single-column PRIMARY KEY or UNIQUE index on `id`"),
            "{uniq_err}"
        );
        let pg_uniq_sql = pg_where_id_uniqueness_sql("public", "items", "id");
        assert!(pg_uniq_sql.contains("AND i.indimmediate"), "{pg_uniq_sql}");
        assert!(pg_uniq_sql.contains("AND i.indnkeyatts = 1"), "{pg_uniq_sql}");
        assert!(
            pg_uniq_sql.contains(
                "AND NOT (c.relkind = 'r' AND EXISTS (SELECT 1 FROM pg_inherits ih WHERE ih.inhparent = c.oid))"
            ),
            "must reject ordinary INHERITS parents while keeping partitioned tables (relkind = 'p') accepted: {pg_uniq_sql}"
        );
        assert!(
            !pg_uniq_sql.contains("c.relkind = 'p'"),
            "declaratively partitioned tables must stay accepted: {pg_uniq_sql}"
        );

        // Live MySQL/MariaDB `VIRTUAL GENERATED` preflight rejects BOTH predicate columns AND
        // mapped document columns (like `title`), while allowing `STORED GENERATED` columns and
        // unmapped virtual columns (polled `every` sources do not run this live check).
        let pred =
            talonsearch_cdc_common::RowPredicate::from_json(&json!({"published": true})).unwrap();
        let vgen_problems = mysql_where_column_problems_from_rows(
            "app.items",
            "id",
            &pred,
            &["id".into(), "title".into(), "body".into()],
            &[
                vec![Some("id".into()), Some("bigint unsigned".into()), None, Some(String::new())],
                vec![
                    Some("title".into()),
                    Some("varchar(255)".into()),
                    Some("utf8mb4".into()),
                    Some("VIRTUAL GENERATED".into()),
                ],
                vec![
                    Some("body".into()),
                    Some("text".into()),
                    Some("utf8mb4".into()),
                    Some("STORED GENERATED".into()),
                ],
                vec![
                    Some("unused_vgen".into()),
                    Some("varchar(64)".into()),
                    Some("utf8mb4".into()),
                    Some("VIRTUAL GENERATED".into()),
                ],
                vec![
                    Some("published".into()),
                    Some("tinyint(1)".into()),
                    None,
                    Some(String::new()),
                ],
            ],
        );
        assert_eq!(vgen_problems.len(), 1, "{vgen_problems:?}");
        assert!(vgen_problems[0].contains("mapped column `title`"), "{}", vgen_problems[0]);
        assert!(vgen_problems[0].contains("VIRTUAL GENERATED"), "{}", vgen_problems[0]);
        assert!(vgen_problems[0].contains("STORED GENERATED"), "{}", vgen_problems[0]);
        assert!(vgen_problems[0].contains("every"), "{}", vgen_problems[0]);

        // Filtered MySQL tables reject BINARY/VARBINARY/BLOB and ZEROFILL document IDs in live
        // preflight while accepting UTF-8 VARCHAR and plain integer IDs.
        for bad_id in ["varbinary(16)", "binary(16)", "blob", "int(5) unsigned zerofill"] {
            let bin_id_problems = mysql_where_column_problems_from_rows(
                "app.items",
                "id",
                &pred,
                &["id".into(), "title".into()],
                &[
                    vec![Some("id".into()), Some(bad_id.into()), None, Some(String::new())],
                    vec![
                        Some("title".into()),
                        Some("varchar(255)".into()),
                        Some("utf8mb4".into()),
                        Some(String::new()),
                    ],
                ],
            );
            assert_eq!(bin_id_problems.len(), 1, "{bad_id}: {bin_id_problems:?}");
            assert!(
                bin_id_problems[0].contains("document ID column `id`"),
                "{bad_id}: {}",
                bin_id_problems[0]
            );
            assert!(bin_id_problems[0].contains(bad_id), "{bad_id}: {}", bin_id_problems[0]);
        }
        let utf8_id_problems = mysql_where_column_problems_from_rows(
            "app.items",
            "id",
            &pred,
            &["id".into(), "title".into()],
            &[vec![
                Some("id".into()),
                Some("varchar(64)".into()),
                Some("utf8mb4".into()),
                Some(String::new()),
            ]],
        );
        assert_eq!(utf8_id_problems, Vec::<String>::new());

        // MySQL `vector(3)` and MariaDB `COMPRESSED` columns are rejected on live filtered tables
        // both when referenced by an `exists`-only predicate AND when completely outside both the
        // mapping and predicate, while `enum('compressed','plain')` remains accepted.
        for (pred_json, bad_col_type) in [
            (serde_json::json!({"embedding": {"exists": true}}), "vector(3)"),
            (serde_json::json!({"published": true}), "vector(3)"),
            (serde_json::json!({"published": true}), "varchar(255) /*!100301 COMPRESSED*/"),
            (serde_json::json!({"published": true}), "blob compressed"),
        ] {
            let pred = talonsearch_cdc_common::RowPredicate::from_json(&pred_json).unwrap();
            let vec_problems = mysql_where_column_problems_from_rows(
                "app.items",
                "id",
                &pred,
                &["id".into(), "title".into()],
                &[
                    vec![
                        Some("published".into()),
                        Some("tinyint(1)".into()),
                        None,
                        Some(String::new()),
                    ],
                    vec![
                        Some("mode".into()),
                        Some("enum('compressed','plain')".into()),
                        Some("utf8mb4".into()),
                        Some(String::new()),
                    ],
                    vec![
                        Some("embedding".into()),
                        Some(bad_col_type.into()),
                        None,
                        Some(String::new()),
                    ],
                ],
            );
            assert_eq!(vec_problems.len(), 1, "{bad_col_type}: {vec_problems:?}");
            assert!(
                vec_problems[0].contains("column `embedding`"),
                "{bad_col_type}: {}",
                vec_problems[0]
            );
            assert!(vec_problems[0].contains(bad_col_type), "{bad_col_type}: {}", vec_problems[0]);
            assert!(vec_problems[0].contains("every"), "{bad_col_type}: {}", vec_problems[0]);
        }

        // Live MySQL/MariaDB FK action validation rejects on MariaDB and MySQL < 9.6:
        // - ON DELETE CASCADE on ANY column of the filtered table (even a non-predicate column
        //   like `category_id`)
        // - Value-rewriting actions (SET NULL / SET DEFAULT / ON UPDATE CASCADE) on `where` cols,
        //   the document-ID column (`id`), `soft_delete` (`deleted_at`), OR any mapped content
        //   column (`category_label`)
        // while allowing RESTRICT / NO ACTION, unrelated unmapped columns, and MySQL >= 9.6.
        // Polled `every` sources do not invoke `unsupported_mysql_where_columns`.
        let fk_rows = [
            vec![
                Some("parent_id".into()),
                Some("fk_parent".into()),
                Some("SET NULL".into()),
                Some("NO ACTION".into()),
            ],
            vec![
                Some("tenant_id".into()),
                Some("fk_tenant".into()),
                Some("RESTRICT".into()),
                Some("CASCADE".into()),
            ],
            vec![
                Some("id".into()),
                Some("fk_doc_id".into()),
                Some("RESTRICT".into()),
                Some("CASCADE".into()),
            ],
            vec![
                Some("deleted_at".into()),
                Some("fk_soft_delete".into()),
                Some("SET NULL".into()),
                Some("NO ACTION".into()),
            ],
            vec![
                Some("category_label".into()),
                Some("fk_mapped_content".into()),
                Some("SET NULL".into()),
                Some("NO ACTION".into()),
            ],
            vec![
                Some("tenant_id".into()),
                Some("fk_safe".into()),
                Some("RESTRICT".into()),
                Some("NO ACTION".into()),
            ],
            vec![
                Some("category_id".into()),
                Some("fk_category".into()),
                Some("CASCADE".into()),
                Some("NO ACTION".into()),
            ],
            vec![
                Some("other_col".into()),
                Some("fk_other_upd".into()),
                Some("RESTRICT".into()),
                Some("CASCADE".into()),
            ],
        ];
        let fk_problems = mysql_where_fk_problems_from_rows(
            "app.items",
            "id",
            &["parent_id", "tenant_id"],
            &["id", "title", "category_label", "deleted_at"],
            "11.4.2-MariaDB",
            &fk_rows,
        );
        assert_eq!(fk_problems.len(), 6, "{fk_problems:?}");
        assert!(fk_problems[0].contains("ON DELETE SET NULL"), "{}", fk_problems[0]);
        assert!(fk_problems[0].contains("every"), "{}", fk_problems[0]);
        assert!(fk_problems[1].contains("ON UPDATE CASCADE"), "{}", fk_problems[1]);
        assert!(fk_problems[2].contains("document ID column `id`"), "{}", fk_problems[2]);
        assert!(fk_problems[2].contains("ON UPDATE CASCADE"), "{}", fk_problems[2]);
        assert!(fk_problems[2].contains("every"), "{}", fk_problems[2]);
        assert!(fk_problems[3].contains("mapped column `deleted_at`"), "{}", fk_problems[3]);
        assert!(fk_problems[3].contains("ON DELETE SET NULL"), "{}", fk_problems[3]);
        assert!(fk_problems[4].contains("mapped column `category_label`"), "{}", fk_problems[4]);
        assert!(fk_problems[4].contains("ON DELETE SET NULL"), "{}", fk_problems[4]);
        assert!(fk_problems[5].contains("ON DELETE CASCADE"), "{}", fk_problems[5]);
        assert!(fk_problems[5].contains("category_id"), "{}", fk_problems[5]);
        assert!(fk_problems[5].contains("every"), "{}", fk_problems[5]);

        // On MySQL >= 9.6, InnoDB binlogs FK row mutations so live streaming is allowed.
        let fk_problems_96 = mysql_where_fk_problems_from_rows(
            "app.items",
            "id",
            &["parent_id", "tenant_id"],
            &["id", "title", "category_label", "deleted_at"],
            "9.6.0",
            &fk_rows,
        );
        assert_eq!(fk_problems_96, Vec::<String>::new(), "{fk_problems_96:?}");
        assert!(
            where_id_uniqueness_problem_for_table("app.items", "id", false, false, true).is_none(),
            "absent renamed-away MySQL table with resumable checkpoint must proceed so apply_ddl clears it"
        );
        assert!(
            where_id_uniqueness_problem_for_table("app.items", "id", false, false, false).is_some(),
            "absent table without resumable checkpoint must fail"
        );
        assert!(
            where_id_uniqueness_problem_for_table("app.items", "id", true, false, true).is_some(),
            "present table without unique doc ID must fail even when resuming"
        );

        // Polled (`every`) and manual `sync` (`read_docs`) also enforce `non_unique_where_id`
        // before sampling or writing (using the same mock PostgreSQL extended-query server).
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let seen_poll = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen_srv = Arc::clone(&seen_poll);
            let server = std::thread::spawn(move || {
                for mut s in listener.incoming().map(Result::unwrap) {
                    let mut len_buf = [0u8; 4];
                    if s.read_exact(&mut len_buf).is_err() {
                        break;
                    }
                    s.read_exact(&mut vec![0u8; (u32::from_be_bytes(len_buf) as usize) - 4])
                        .unwrap();
                    s.write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I").unwrap();
                    let (mut hdr, mut parsed_sql) = ([0u8; 5], String::new());
                    while s.read_exact(&mut hdr).is_ok() {
                        let len = u32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
                        let mut body = vec![0u8; len.saturating_sub(4)];
                        s.read_exact(&mut body).unwrap();
                        match hdr[0] {
                            b'X' => break,
                            b'Q' => s.write_all(b"Z\0\0\0\x05I").unwrap(),
                            b'P' => {
                                let rest = body.strip_prefix(&[0]).unwrap_or(&body);
                                let end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
                                parsed_sql = String::from_utf8_lossy(&rest[..end]).into_owned();
                            }
                            b'S' => {
                                let sql = std::mem::take(&mut parsed_sql);
                                if sql == "SELECT '__done__'" {
                                    s.write_all(b"Z\0\0\0\x05I").unwrap();
                                    return;
                                }
                                seen_srv.lock().unwrap().push(sql);
                                // Return 0 rows for both `is_view` and `indisunique`: base table
                                // without an immediate single-column unique index on `id`.
                                s.write_all(
                                    b"1\0\0\0\x042\0\0\0\x04n\0\0\0\x04C\0\0\0\rSELECT 0\0Z\0\0\0\x05I",
                                )
                                .unwrap();
                            }
                            _ => {}
                        }
                    }
                }
            });
            let url = format!("postgres://repl@127.0.0.1:{port}/app?sslmode=disable");
            let db = Database::connect_info(&url).unwrap();
            let src: Source = serde_json::from_str(&format!(
                r#"{{"url": "{url}", "table": "items", "every": "5m", "where": {{"published": true}}}}"#
            ))
            .unwrap();
            let schema: talonsearch_core::IndexSchema =
                serde_json::from_value(json!({ "fields": { "title": "title" } })).unwrap();
            let mapper = Arc::new(DocMapper::new(&schema));
            let err = db.read_docs(&src, &mapper, Some(5), |_| Ok(())).unwrap_err().to_string();
            let _ = db.rows("SELECT '__done__'");
            server.join().unwrap();
            assert!(err.contains("single-column PRIMARY KEY or UNIQUE index on `id`"), "{err}");
            let queries = seen_poll.lock().unwrap();
            assert!(
                queries.iter().any(|q| q.contains("AND i.indimmediate")),
                "polled read_docs must run immediate single-column uniqueness check: {queries:?}"
            );
        }

        // MySQL unique-ID ownership query accepts single-column unique prefix indexes such as
        // `UNIQUE KEY (slug(64))` (no `SUB_PART IS NULL` rejection) while still rejecting
        // non-unique indexes (`NON_UNIQUE = 0`) and composite unique keys (`COUNT(*) = 1`).
        let mysql_uniq_sql = mysql_where_id_uniqueness_sql("app", "items", "slug");
        assert!(mysql_uniq_sql.contains("AND NON_UNIQUE = 0"), "{mysql_uniq_sql}");
        assert!(mysql_uniq_sql.contains("HAVING COUNT(*) = 1"), "{mysql_uniq_sql}");
        assert!(
            mysql_uniq_sql.contains("MAX(LOWER(COLUMN_NAME)) = LOWER('slug')"),
            "{mysql_uniq_sql}"
        );
        assert!(!mysql_uniq_sql.contains("SUB_PART"), "{mysql_uniq_sql}");

        // Polled (`every`) `check` (`read_docs`) and manual `sync` (`sync_index`) reject a
        // filtered MySQL table OR view whose document ID is `VARBINARY` or `BINARY` BEFORE
        // publishing any copy (verified against a mock MySQL text-protocol server).
        for (idx_i, (table_type, bad_id_type)) in [
            ("BASE TABLE", "varbinary(16)"),
            ("BASE TABLE", "binary(16)"),
            ("VIEW", "varbinary(16)"),
        ]
        .into_iter()
        .enumerate()
        {
            fn write_mysql_pkt(s: &mut std::net::TcpStream, seq: u8, payload: &[u8]) {
                let len = payload.len();
                let hdr = [len as u8, (len >> 8) as u8, (len >> 16) as u8, seq];
                s.write_all(&hdr).unwrap();
                s.write_all(payload).unwrap();
            }
            fn lenenc(v: &str) -> Vec<u8> {
                let mut b = vec![v.len() as u8];
                b.extend_from_slice(v.as_bytes());
                b
            }
            fn col_def(name: &str) -> Vec<u8> {
                let mut p = Vec::new();
                for part in ["def", "", "", "", name, name] {
                    p.extend_from_slice(&lenenc(part));
                }
                p.push(0x0c);
                p.extend_from_slice(&[33, 0]); // utf8mb4
                p.extend_from_slice(&255u32.to_le_bytes());
                p.push(0xfd); // VAR_STRING
                p.extend_from_slice(&[0, 0, 0, 0, 0]);
                p
            }
            fn send_text_result(
                s: &mut std::net::TcpStream,
                cols: &[&str],
                rows: &[Vec<Option<&str>>],
            ) {
                let mut seq = 1u8;
                write_mysql_pkt(s, seq, &[cols.len() as u8]);
                seq += 1;
                for &c in cols {
                    write_mysql_pkt(s, seq, &col_def(c));
                    seq += 1;
                }
                write_mysql_pkt(s, seq, &[0xfe, 0, 0, 2, 0]); // EOF
                seq += 1;
                for row in rows {
                    let mut p = Vec::new();
                    for cell in row {
                        match cell {
                            Some(v) => p.extend_from_slice(&lenenc(v)),
                            None => p.push(0xfb),
                        }
                    }
                    write_mysql_pkt(s, seq, &p);
                    seq += 1;
                }
                write_mysql_pkt(s, seq, &[0xfe, 0, 0, 2, 0]); // EOF
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let bad_type = bad_id_type.to_owned();
            let tbl_type = table_type.to_owned();
            let server = std::thread::spawn(move || {
                for mut s in listener.incoming().map(Result::unwrap) {
                    // Minimal HandshakeV10
                    let mut hs = vec![10u8];
                    hs.extend_from_slice(b"8.0.36\0");
                    hs.extend_from_slice(&1u32.to_le_bytes()); // conn_id
                    hs.extend_from_slice(b"12345678\0"); // auth1
                    hs.extend_from_slice(&0xffffu16.to_le_bytes()); // cap_low
                    hs.push(33); // charset
                    hs.extend_from_slice(&2u16.to_le_bytes()); // status
                    hs.extend_from_slice(&0x0008u16.to_le_bytes()); // cap_high (PLUGIN_AUTH)
                    hs.push(21); // auth len
                    hs.extend_from_slice(&[0u8; 10]);
                    hs.extend_from_slice(b"123456789012\0");
                    hs.extend_from_slice(b"mysql_native_password\0");
                    write_mysql_pkt(&mut s, 0, &hs);
                    // Read HandshakeResponse41
                    let mut hdr = [0u8; 4];
                    if s.read_exact(&mut hdr).is_err() {
                        break;
                    }
                    let len =
                        (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
                    let mut body = vec![0u8; len];
                    s.read_exact(&mut body).unwrap();
                    write_mysql_pkt(&mut s, hdr[3].wrapping_add(1), &[0x00, 0, 0, 2, 0, 0, 0]); // OK
                                                                                                // Command loop
                    while s.read_exact(&mut hdr).is_ok() {
                        let len = (hdr[0] as usize)
                            | ((hdr[1] as usize) << 8)
                            | ((hdr[2] as usize) << 16);
                        let mut cmd = vec![0u8; len];
                        s.read_exact(&mut cmd).unwrap();
                        if cmd.first() == Some(&0x01) {
                            break; // COM_QUIT
                        }
                        if cmd.first() == Some(&0x03) {
                            let sql = String::from_utf8_lossy(&cmd[1..]).into_owned();
                            if sql == "SELECT '__done__'" {
                                send_text_result(&mut s, &["x"], &[]);
                                return;
                            } else if sql.contains("SET SESSION") {
                                write_mysql_pkt(&mut s, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                            } else if sql.contains("INFORMATION_SCHEMA.VIEWS") {
                                panic!("MySQL `is_view` must query INFORMATION_SCHEMA.TABLES, not INFORMATION_SCHEMA.VIEWS: {sql}");
                            } else if sql.contains("INFORMATION_SCHEMA.TABLES") {
                                if sql.contains("TABLE_TYPE = 'VIEW'") {
                                    let rows = if tbl_type == "VIEW" {
                                        vec![vec![Some("1")]]
                                    } else {
                                        vec![]
                                    };
                                    send_text_result(&mut s, &["1"], &rows);
                                } else {
                                    send_text_result(
                                        &mut s,
                                        &["TABLE_TYPE"],
                                        &[vec![Some(tbl_type.as_str())]],
                                    );
                                }
                            } else if sql.contains("INFORMATION_SCHEMA.STATISTICS") {
                                // Single-column unique PK on `id`
                                send_text_result(&mut s, &["INDEX_NAME"], &[vec![Some("PRIMARY")]]);
                            } else if sql.contains("INFORMATION_SCHEMA.COLUMNS") {
                                send_text_result(
                                    &mut s,
                                    &["COLUMN_NAME", "COLUMN_TYPE", "CHARACTER_SET_NAME"],
                                    &[vec![Some("id"), Some(bad_type.as_str()), None]],
                                );
                            } else {
                                send_text_result(&mut s, &["ok"], &[]);
                            }
                        }
                    }
                }
            });
            let url = format!("mysql://u@127.0.0.1:{port}/app?sslmode=disable");
            let db = Database::connect_info(&url).unwrap();
            let src: Source = serde_json::from_str(&format!(
                r#"{{"url": "{url}", "table": "items", "every": "5m", "where": {{"published": true}}}}"#
            ))
            .unwrap();
            let schema: talonsearch_core::IndexSchema =
                serde_json::from_value(json!({ "fields": { "id": "text_id", "title": "title" } }))
                    .unwrap();
            let mapper = Arc::new(DocMapper::new(&schema));

            // Polled `check` (`read_docs`) rejects VARBINARY / BINARY doc ID.
            let check_err =
                db.read_docs(&src, &mapper, Some(3), |_| Ok(())).unwrap_err().to_string();
            assert!(check_err.contains("document ID column `id`"), "{bad_id_type}: {check_err}");
            assert!(check_err.contains(bad_id_type), "{bad_id_type}: {check_err}");

            // Manual `sync` (`sync_index`) also rejects BEFORE publishing any copy or `.where-filtered`.
            let sync_dir = std::env::temp_dir()
                .join(format!("talon_mysql_sync_binid_{}_{idx_i}", std::process::id()));
            let _ = std::fs::remove_dir_all(&sync_dir);
            let eng = TalonEngine::create_empty(&sync_dir.join("items"), schema).unwrap();
            let sync_err = db::sync_index(
                &db,
                &src,
                &eng,
                true,
                &sync_dir,
                "items",
                &talonsearch_cdc_common::SkippedRows::default(),
            )
            .unwrap_err()
            .to_string();
            assert!(sync_err.contains("document ID column `id`"), "{bad_id_type}: {sync_err}");
            assert!(!eng.is_complete(&db.rows_id(&src)));
            assert!(!db::where_filtered_file(&sync_dir, "items").exists());

            let _ = db.rows("SELECT '__done__'");
            server.join().unwrap();
            drop(eng);
            let _ = std::fs::remove_dir_all(&sync_dir);
        }

        // MySQL `is_view` queries `INFORMATION_SCHEMA.TABLES` (`TABLE_TYPE = 'VIEW'`, visible to
        // `SELECT`-only logins without `SHOW VIEW`): a filtered view with valid integer IDs passes
        // `check` (`read_docs`) and manual `sync` (`sync_index`) without a unique index, whereas a
        // filtered base table without a qualifying unique index is still rejected.
        for (idx_i, table_type) in ["VIEW", "BASE TABLE"].into_iter().enumerate() {
            fn write_pkt(s: &mut std::net::TcpStream, seq: u8, payload: &[u8]) {
                let len = payload.len();
                let hdr = [len as u8, (len >> 8) as u8, (len >> 16) as u8, seq];
                s.write_all(&hdr).unwrap();
                s.write_all(payload).unwrap();
            }
            fn lenenc_s(v: &str) -> Vec<u8> {
                let mut b = vec![v.len() as u8];
                b.extend_from_slice(v.as_bytes());
                b
            }
            fn col_def_t(name: &str, col_type: u8) -> Vec<u8> {
                let mut p = Vec::new();
                for part in ["def", "", "", "", name, name] {
                    p.extend_from_slice(&lenenc_s(part));
                }
                p.push(0x0c);
                p.extend_from_slice(&[33, 0]);
                p.extend_from_slice(&255u32.to_le_bytes());
                p.push(col_type);
                p.extend_from_slice(&[0, 0, 0, 0, 0]);
                p
            }
            fn send_res(
                s: &mut std::net::TcpStream,
                cols: &[(&str, u8)],
                rows: &[Vec<Option<&str>>],
            ) {
                let mut seq = 1u8;
                write_pkt(s, seq, &[cols.len() as u8]);
                seq += 1;
                for &(c, ct) in cols {
                    write_pkt(s, seq, &col_def_t(c, ct));
                    seq += 1;
                }
                write_pkt(s, seq, &[0xfe, 0, 0, 2, 0]);
                seq += 1;
                for row in rows {
                    let mut p = Vec::new();
                    for cell in row {
                        match cell {
                            Some(v) => p.extend_from_slice(&lenenc_s(v)),
                            None => p.push(0xfb),
                        }
                    }
                    write_pkt(s, seq, &p);
                    seq += 1;
                }
                write_pkt(s, seq, &[0xfe, 0, 0, 2, 0]);
            }
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let tbl_type = table_type.to_owned();
            let server = std::thread::spawn(move || {
                for mut s in listener.incoming().map(Result::unwrap) {
                    let mut hs = vec![10u8];
                    hs.extend_from_slice(b"8.0.36\0");
                    hs.extend_from_slice(&1u32.to_le_bytes());
                    hs.extend_from_slice(b"12345678\0");
                    hs.extend_from_slice(&0xffffu16.to_le_bytes());
                    hs.push(33);
                    hs.extend_from_slice(&2u16.to_le_bytes());
                    hs.extend_from_slice(&0x0008u16.to_le_bytes());
                    hs.push(21);
                    hs.extend_from_slice(&[0u8; 10]);
                    hs.extend_from_slice(b"123456789012\0");
                    hs.extend_from_slice(b"mysql_native_password\0");
                    write_pkt(&mut s, 0, &hs);
                    let mut hdr = [0u8; 4];
                    if s.read_exact(&mut hdr).is_err() {
                        break;
                    }
                    let len =
                        (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
                    let mut body = vec![0u8; len];
                    s.read_exact(&mut body).unwrap();
                    write_pkt(&mut s, hdr[3].wrapping_add(1), &[0x00, 0, 0, 2, 0, 0, 0]);
                    while s.read_exact(&mut hdr).is_ok() {
                        let len = (hdr[0] as usize)
                            | ((hdr[1] as usize) << 8)
                            | ((hdr[2] as usize) << 16);
                        let mut cmd = vec![0u8; len];
                        s.read_exact(&mut cmd).unwrap();
                        if cmd.first() == Some(&0x01) {
                            break;
                        }
                        if cmd.first() == Some(&0x03) {
                            let sql = String::from_utf8_lossy(&cmd[1..]).into_owned();
                            if sql == "SELECT '__done__'" {
                                send_res(&mut s, &[("x", 0xfd)], &[]);
                                return;
                            } else if sql.contains("SET SESSION") {
                                write_pkt(&mut s, 1, &[0x00, 0, 0, 2, 0, 0, 0]);
                            } else if sql.contains("INFORMATION_SCHEMA.VIEWS") {
                                panic!("SELECT-only MySQL login must not query INFORMATION_SCHEMA.VIEWS: {sql}");
                            } else if sql.contains("INFORMATION_SCHEMA.TABLES")
                                && sql.contains("TABLE_TYPE = 'VIEW'")
                            {
                                let rows =
                                    if tbl_type == "VIEW" { vec![vec![Some("1")]] } else { vec![] };
                                send_res(&mut s, &[("1", 0x03)], &rows);
                            } else if sql.contains("INFORMATION_SCHEMA.STATISTICS") {
                                // No unique index (views have none; base table lacks one).
                                send_res(&mut s, &[("INDEX_NAME", 0xfd)], &[]);
                            } else if sql.contains("INFORMATION_SCHEMA.COLUMNS") {
                                if sql.contains("CHARACTER_SET_NAME") {
                                    send_res(
                                        &mut s,
                                        &[
                                            ("COLUMN_NAME", 0xfd),
                                            ("COLUMN_TYPE", 0xfd),
                                            ("CHARACTER_SET_NAME", 0xfd),
                                        ],
                                        &[vec![Some("id"), Some("int"), None]],
                                    );
                                } else {
                                    send_res(
                                        &mut s,
                                        &[("COLUMN_NAME", 0xfd), ("COLUMN_TYPE", 0xfd)],
                                        &[
                                            vec![Some("id"), Some("int")],
                                            vec![Some("title"), Some("varchar(255)")],
                                            vec![Some("published"), Some("tinyint(1)")],
                                        ],
                                    );
                                }
                            } else {
                                // SELECT query returning one matching row.
                                send_res(
                                    &mut s,
                                    &[("id", 0x03), ("title", 0xfd), ("published", 0x01)],
                                    &[vec![Some("7"), Some("View Doc"), Some("1")]],
                                );
                            }
                        }
                    }
                }
            });
            let url = format!("mysql://u@127.0.0.1:{port}/app?sslmode=disable");
            let db = Database::connect_info(&url).unwrap();
            let src: Source = serde_json::from_str(&format!(
                r#"{{"url": "{url}", "table": "items_v", "every": "5m", "where": {{"published": true}}}}"#
            ))
            .unwrap();
            let schema: talonsearch_core::IndexSchema =
                serde_json::from_value(json!({ "fields": { "title": "title" } })).unwrap();
            let mapper = Arc::new(DocMapper::new(&schema));
            assert_eq!(db.is_view("app", "items_v").unwrap(), table_type == "VIEW");

            let sync_dir = std::env::temp_dir()
                .join(format!("talon_mysql_is_view_{}_{idx_i}", std::process::id()));
            let _ = std::fs::remove_dir_all(&sync_dir);
            let eng = TalonEngine::create_empty(&sync_dir.join("items_v"), schema).unwrap();
            if table_type == "VIEW" {
                let mut seen = Vec::new();
                db.read_docs(&src, &mapper, Some(3), |d| {
                    seen.push((d.id, d.title));
                    Ok(())
                })
                .unwrap();
                assert_eq!(seen, vec![(7, "View Doc".to_owned())]);
                db::sync_index(
                    &db,
                    &src,
                    &eng,
                    true,
                    &sync_dir,
                    "items_v",
                    &talonsearch_cdc_common::SkippedRows::default(),
                )
                .unwrap();
                assert_eq!(eng.get_doc(7).unwrap().unwrap().title, "View Doc");
            } else {
                let err = db.read_docs(&src, &mapper, Some(3), |_| Ok(())).unwrap_err().to_string();
                assert!(err.contains("single-column PRIMARY KEY or UNIQUE index on `id`"), "{err}");
            }

            let _ = db.rows("SELECT '__done__'");
            server.join().unwrap();
            drop(eng);
            let _ = std::fs::remove_dir_all(&sync_dir);
        }
    }
}
