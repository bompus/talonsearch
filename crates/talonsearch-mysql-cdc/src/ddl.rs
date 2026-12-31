//! Reads from a statement in the binlog which tables it empties or replaces without sending their rows.

use crate::binlog::Escapes;
use std::io;

/// A table as a statement names it. Without `db`, it is in the database of the statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Name {
    pub db: Option<String>,
    pub table: String,
}

impl Name {
    /// `schema.table`, for a statement that ran in the database `schema`.
    pub(crate) fn key(&self, schema: &str) -> String {
        format!("{}.{}", self.db.as_deref().unwrap_or(schema), self.table)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Ddl {
    /// Tables that no longer exist, or were made again without rows.
    pub gone: Vec<Name>,
    /// Tables with rows that the binlog does not have, or without some that it does not delete.
    pub replaced: Vec<Name>,
    pub dropped_database: Option<String>,
}

/// The length of the comment that `s` begins with. Without a gap after it, `--` is two signs.
pub(crate) fn comment_len(s: &[u8]) -> Option<usize> {
    let gap = |c: &u8| c.is_ascii_whitespace() || c.is_ascii_control();
    let (start, end): (_, &[u8]) = match s {
        [b'/', b'*', ..] => (2, b"*/"),
        [b'#', ..] => (1, b"\n"),
        [b'-', b'-', after @ ..] if after.first().is_none_or(gap) => (2, b"\n"),
        _ => return None,
    };
    let at = s[start..].windows(end.len()).position(|w| w == end);
    Some(at.map_or(s.len(), |at| start + at + end.len()))
}

/// Skips white space and comments.
fn skip_gap(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        match comment_len(s.as_bytes()) {
            Some(len) => s = &s[len..],
            None => return s,
        }
    }
}

/// The sign that ends the text or quoted name that begins with `first`. MariaDB has names in brackets
/// in its mode for SQL Server. Elsewhere, no statement has a bracket outside of a text.
pub(crate) fn closing(first: u8) -> Option<u8> {
    match first {
        b'\'' | b'"' | b'`' => Some(first),
        b'[' => Some(b']'),
        _ => None,
    }
}

/// Reads one name, quoted or plain, and returns what follows it.
fn name(s: &str) -> Option<(String, &str)> {
    let quote = s.bytes().next().filter(|c| *c != b'\'').and_then(closing);
    let Some(q) = quote.map(char::from) else {
        let end = s
            .find(|c: char| c.is_ascii() && !(c.is_ascii_alphanumeric() || matches!(c, '_' | '$')))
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

/// Reads `name` or `database.name`.
fn table_name(s: &str) -> Option<(Name, &str)> {
    let (first, rest) = name(s)?;
    let Some(after) = skip_gap(rest).strip_prefix('.') else {
        return Some((Name { db: None, table: first }, rest));
    };
    let (table, rest) = name(skip_gap(after))?;
    Some((Name { db: Some(first), table }, rest))
}

/// Returns what follows the text or name that `s` begins with, in `quote`s.
fn after_quoted(s: &str, quote: u8, escapes: bool) -> &str {
    let b = s.as_bytes();
    let mut i = 1;
    while i < b.len() {
        if b[i] == quote {
            // A doubled quote stands for the quote itself.
            if b.get(i + 1) != Some(&quote) {
                return &s[i + 1..];
            }
            i += 1;
        } else if b[i] == b'\\' && escapes {
            i += 1;
        }
        i += 1;
    }
    ""
}

/// What is left of a statement.
struct Reader<'a>(&'a str, Escapes);

impl Reader<'_> {
    /// Skips the next word if it is one of `words`, and not a quoted name.
    fn skip(&mut self, words: &[&str]) -> bool {
        let s = skip_gap(self.0);
        match name(s).filter(|_| !s.starts_with(['`', '"', '['])) {
            Some((w, rest)) if words.iter().any(|k| w.eq_ignore_ascii_case(k)) => {
                self.0 = rest;
                true
            }
            _ => false,
        }
    }

    fn skip_if_exists(&mut self) {
        if self.skip(&["IF"]) {
            self.skip(&["EXISTS"]);
        }
    }

    fn comma(&mut self) -> bool {
        let rest = skip_gap(self.0).strip_prefix(',');
        self.0 = rest.unwrap_or(self.0);
        rest.is_some()
    }

    fn table(&mut self) -> Option<Name> {
        let (name, rest) = table_name(skip_gap(self.0))?;
        self.0 = rest;
        Some(name)
    }

    /// Skips one name, text or sign. Returns whether there was one.
    fn skip_any(&mut self) -> bool {
        let s = skip_gap(self.0);
        let Some(first) = s.chars().next() else {
            return false;
        };
        self.0 = match first {
            '\'' => after_quoted(s, b'\'', self.1.single),
            '"' => after_quoted(s, b'"', self.1.double),
            '`' => after_quoted(s, b'`', false),
            '[' => after_quoted(s, b']', false),
            _ => name(s).map_or(&s[first.len_utf8()..], |(_, rest)| rest),
        };
        true
    }
}

pub(crate) fn read(sql: &str, escapes: Escapes) -> Ddl {
    let mut out = Ddl::default();
    let mut r = Reader(sql, escapes);
    if r.skip(&["DROP"]) {
        if r.skip(&["DATABASE", "SCHEMA"]) {
            r.skip_if_exists();
            out.dropped_database = name(skip_gap(r.0)).map(|(db, _)| db);
        } else if r.skip(&["TABLE", "TABLES"]) {
            r.skip_if_exists();
            out.gone.extend(r.table());
            while r.comma() {
                out.gone.extend(r.table());
            }
        }
    } else if r.skip(&["CREATE"]) {
        if r.skip(&["OR"]) && r.skip(&["REPLACE"]) && r.skip(&["TABLE"]) {
            out.gone.extend(r.table());
        }
    } else if r.skip(&["RENAME"]) {
        if r.skip(&["TABLE", "TABLES"]) {
            r.skip_if_exists();
            out.gone.extend(r.table());
            loop {
                if r.skip(&["TO"]) {
                    out.replaced.extend(r.table());
                } else if r.comma() {
                    out.gone.extend(r.table());
                } else if !r.skip_any() {
                    break;
                }
            }
        }
    } else if r.skip(&["ALTER"]) {
        while r.skip(&["ONLINE", "IGNORE"]) {}
        if r.skip(&["TABLE"]) {
            r.skip_if_exists();
            if let Some(table) = r.table() {
                read_alter(r, table, &mut out);
            }
        }
    }
    out
}

/// Returns the target table of an `ALTER [ONLINE|IGNORE] TABLE [IF EXISTS] <name>`,
/// `DROP [ONLINE|OFFLINE] INDEX ... ON <name>`, or
/// `CREATE [OR REPLACE] ... INDEX ... ON <name>` statement, or `None` for any other statement.
pub(crate) fn altered_table(sql: &str, escapes: Escapes) -> Option<Name> {
    let mut r = Reader(sql, escapes);
    if r.skip(&["ALTER"]) {
        while r.skip(&["ONLINE", "IGNORE"]) {}
        if !r.skip(&["TABLE"]) {
            return None;
        }
        r.skip_if_exists();
        return r.table();
    }
    if r.skip(&["DROP"]) {
        while r.skip(&["ONLINE", "OFFLINE"]) {}
        if !r.skip(&["INDEX"]) {
            return None;
        }
        while !r.skip(&["ON"]) {
            if !r.skip_any() {
                return None;
            }
        }
        return r.table();
    }
    if r.skip(&["CREATE"]) {
        if r.skip(&["OR"]) && !r.skip(&["REPLACE"]) {
            return None;
        }
        while r.skip(&["UNIQUE", "FULLTEXT", "SPATIAL", "ONLINE", "OFFLINE"]) {}
        if !r.skip(&["INDEX"]) {
            return None;
        }
        while !r.skip(&["ON"]) {
            if !r.skip_any() {
                return None;
            }
        }
        return r.table();
    }
    None
}

fn read_alter(mut r: Reader<'_>, table: Name, out: &mut Ddl) {
    // Once each, however often the statement says it: the name can be long.
    let (mut is_gone, mut is_replaced) = (false, false);
    let mut replace = |out: &mut Ddl| {
        if !std::mem::replace(&mut is_replaced, true) {
            out.replaced.push(table.clone());
        }
    };
    loop {
        if r.skip(&["RENAME"]) {
            r.skip(&["TO", "AS"]);
            if !r.skip(&["COLUMN", "INDEX", "KEY"]) {
                if !std::mem::replace(&mut is_gone, true) {
                    out.gone.push(table.clone());
                }
                // Without a database, this is in the default one of the session, not in that of
                // `table`. Both servers refuse it when there is none.
                out.replaced.extend(r.table());
            }
        } else if r.skip(&["TRUNCATE", "DROP", "EXCHANGE", "CONVERT", "IMPORT", "DISCARD"]) {
            // Of the table itself, or of another one that takes or gives the rows of a partition.
            if r.skip(&["PARTITION", "TABLESPACE"]) {
                replace(out);
            } else if r.skip(&["TABLE"]) {
                replace(out);
                out.replaced.extend(r.table());
            }
        } else if r.skip(&["TABLE"]) {
            // `EXCHANGE PARTITION p WITH TABLE t` and `CONVERT PARTITION p TO TABLE t`.
            out.replaced.extend(r.table());
        } else if !r.skip_any() {
            return;
        }
    }
}

/// An XA statement, which can hold the rows of a transaction back until much later.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Xa {
    Start,
    /// `XA COMMIT` or `XA ROLLBACK` of a prepared transaction.
    End {
        xid: String,
        is_commit: bool,
    },
}

pub(crate) fn read_xa(sql: &str) -> Option<Xa> {
    let mut r = Reader(sql, Escapes { single: true, double: true });
    if !r.skip(&["XA"]) {
        return None;
    }
    if r.skip(&["START", "BEGIN"]) {
        return Some(Xa::Start);
    }
    let is_commit = r.skip(&["COMMIT"]);
    (is_commit || r.skip(&["ROLLBACK"]))
        .then(|| Xa::End { xid: r.0.split_whitespace().collect(), is_commit })
}

/// Reads the table from `TRUNCATE [TABLE] [db.]name`, or returns `None` for another statement.
pub(crate) fn truncate_target(sql: &str) -> Option<io::Result<Name>> {
    let mut r = Reader(sql, Escapes { single: true, double: true });
    r.skip(&["TRUNCATE"]).then(|| {
        // `TRUNCATE table` empties a table only when a name follows, so the word is never the name.
        r.skip(&["TABLE"]);
        let read = table_name(skip_gap(r.0));
        // Anything else touching the name means it was not read whole.
        let is_whole = |rest: &str| {
            rest.is_empty() || rest.starts_with([';', '/', '#']) || skip_gap(rest) != rest
        };
        read.filter(|(_, rest)| is_whole(rest)).map(|(name, _)| name).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("cannot tell which table this empties: {sql}"),
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Escapes = Escapes { single: true, double: true };

    fn shown(names: &[Name]) -> String {
        names.iter().map(|n| n.key("")).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn a_statement_names_the_tables_it_changes() {
        for (sql, gone, replaced) in [
            ("DROP TABLE a", ".a", ""),
            ("/* x */ drop table if exists `a b`, s.`c` /* generated by server */", ".a b s.c", ""),
            ("DROP TEMPORARY TABLE a", "", ""),
            ("DROP INDEX a ON b", "", ""),
            ("CREATE OR REPLACE TABLE a (id int)", ".a", ""),
            ("CREATE TABLE a (id int)", "", ""),
            ("RENAME TABLE a TO b, s.c WAIT 5 TO a", ".a s.c", ".b .a"),
            ("ALTER TABLE a RENAME b", ".a", ".b"),
            (
                "ALTER IGNORE TABLE s.a ADD x int COMMENT 'it\\'s RENAME q', RENAME TO b",
                "s.a",
                ".b",
            ),
            ("ALTER TABLE a RENAME COLUMN x TO y, RENAME KEY k TO l", "", ""),
            ("ALTER TABLE a ADD `RENAME` int", "", ""),
            ("ALTER TABLE [a] ADD [old]] RENAME b] int", "", ""),
            ("ALTER TABLE a ADD [it's] int, RENAME [b c]", ".a", ".b c"),
            ("ALTER TABLE a TRUNCATE PARTITION p, q", "", ".a"),
            ("ALTER TABLE a DROP PARTITION IF EXISTS p", "", ".a"),
            ("ALTER TABLE a EXCHANGE PARTITION p WITH TABLE s.b", "", ".a s.b"),
            ("ALTER TABLE a CONVERT TABLE b TO PARTITION p VALUES LESS THAN (9)", "", ".a .b"),
            ("ALTER TABLE a CONVERT TO CHARACTER SET utf8mb4, DROP COLUMN x", "", ""),
            ("ALTER TABLE a REORGANIZE PARTITION p INTO (PARTITION q VALUES IN (1))", "", ""),
            ("ALTER TABLE a IMPORT TABLESPACE", "", ".a"),
            (
                "ALTER TABLE a DROP PARTITION p, DROP PARTITION q, RENAME b, RENAME c",
                ".a",
                ".a .b .c",
            ),
            ("INSERT INTO a VALUES ('DROP TABLE b')", "", ""),
        ] {
            let ddl = read(sql, ALL);
            assert_eq!((&*shown(&ddl.gone), &*shown(&ddl.replaced)), (gone, replaced), "{sql}");
        }
        assert_eq!(read("DROP DATABASE IF EXISTS `s`", ALL).dropped_database.as_deref(), Some("s"));
    }

    #[test]
    fn a_text_is_no_part_of_the_statement() {
        let names = Escapes { single: true, double: false };
        let none = Escapes { single: false, double: false };
        for (escapes, text) in [
            (ALL, r#""\" TABLE b""#),
            (ALL, r#""\" RENAME TO b""#),
            (ALL, r#""" COMMENT " TABLE b""#),
            (ALL, r#""x"" TABLE b""#),
            (ALL, r#""\\" COMMENT " TABLE b""#),
            (ALL, r#""' TABLE b""#),
            (ALL, r"'\' TABLE b'"),
            (ALL, "'' COMMENT ' TABLE b'"),
            (ALL, "'x'' TABLE b'"),
            (ALL, "'\" TABLE b'"),
            (ALL, "'\\\u{e9}' COMMENT ' TABLE b'"),
            (ALL, r"'', ADD `\` int COMMENT ' TABLE b'"),
            (ALL, "'', ADD `x`` TABLE b` int"),
            (ALL, "'open TABLE b"),
            (names, r#"'', ADD "\" int COMMENT " TABLE b""#),
            (names, r"'\' TABLE b'"),
            (none, r"'\' COMMENT ' TABLE b'"),
            (none, r#""\" COMMENT " TABLE b""#),
        ] {
            let sql = format!("ALTER TABLE a COMMENT {text}");
            assert_eq!(read(&sql, escapes), Ddl::default(), "{sql}");
            if !text.contains("open") {
                let ddl = read(&format!("{sql}, RENAME c"), escapes);
                assert_eq!((&*shown(&ddl.gone), &*shown(&ddl.replaced)), (".a", ".c"), "{sql}");
            }
        }
    }

    #[test]
    fn a_comment_is_no_part_of_the_statement() {
        for comment in ["-- TABLE b", "--\tTABLE b", "--\n", "--", "# TABLE b", "/* TABLE b */"] {
            let sql = format!("ALTER TABLE a ENGINE InnoDB {comment}");
            assert_eq!(read(&sql, ALL), Ddl::default(), "{sql}");
        }
        assert_eq!(shown(&read("ALTER TABLE a RENAME --\n b", ALL).replaced), ".b");
    }

    #[test]
    fn xa_statements_name_their_transaction() {
        assert_eq!(read_xa("XA START X'61',X'',1"), Some(Xa::Start));
        let xid = "X'61',X'',1".to_owned();
        let end = |is_commit| Some(Xa::End { xid: xid.clone(), is_commit });
        assert_eq!(read_xa("XA COMMIT X'61',X'',1"), end(true));
        assert_eq!(read_xa("xa rollback X'61', X'', 1"), end(false));
        assert_eq!(read_xa("XA END X'61',X'',1"), None);
    }

    #[test]
    fn truncate_names_the_right_table() {
        let t = |sql: &str| {
            let name = truncate_target(sql).expect("a TRUNCATE").ok()?;
            Some(format!("{}|{}", name.db.unwrap_or_default(), name.table))
        };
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
        assert!(truncate_target("DROP TABLE a").is_none());

        // `altered_table` recognizes ALTER TABLE, DROP INDEX ... ON <table>, and
        // CREATE [OR REPLACE] ... INDEX ... ON <table> (including MariaDB syntax).
        for (sql, want) in [
            ("ALTER TABLE items ADD COLUMN x INT", Some("app.items")),
            ("DROP INDEX idx_items_id ON items", Some("app.items")),
            ("DROP INDEX IF EXISTS `idx_id` ON `shop`.`items`", Some("shop.items")),
            ("CREATE UNIQUE INDEX idx_id ON items (id)", Some("app.items")),
            ("CREATE OR REPLACE INDEX idx_id ON items (id)", Some("app.items")),
            ("CREATE OR REPLACE UNIQUE INDEX `idx_id` ON `shop`.`items` (id)", Some("shop.items")),
            ("CREATE OR REPLACE FULLTEXT INDEX idx_ft ON shop.items (title)", Some("shop.items")),
            ("CREATE OR REPLACE SPATIAL INDEX idx_sp ON `items` (geo)", Some("app.items")),
            ("DROP TABLE items", None),
        ] {
            assert_eq!(altered_table(sql, ALL).map(|n| n.key("app")).as_deref(), want, "{sql}");
        }
    }
}
