//! Drafts a `talonsearch.json` from the tables in a database.

use crate::db::{Database, TableColumn};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io;
use talonsearch_cdc_common::ColumnKind;
use talonsearch_core::FieldList;

const TITLE: &[&str] =
    &["title", "name", "display_name", "full_name", "subject", "headline", "heading", "label"];
const CODE: &[&str] = &["slug", "sku", "code", "handle", "username", "email", "path"];
const TEXT: &[&str] = &[
    "body",
    "content",
    "description",
    "summary",
    "excerpt",
    "text",
    "article",
    "details",
    "notes",
    "message",
    "bio",
];
const CUSTOMER: &[&str] = &[
    "tenant_id",
    "account_id",
    "workspace_id",
    "organization_id",
    "organisation_id",
    "org_id",
    "company_id",
    "customer_id",
    "team_id",
];
const FILTER: &[&str] = &["category", "type", "kind", "status", "state"];
const TIME: &[&str] = &["year", "published_at", "published_on", "created_at", "created_on"];
const DELETED: &[&str] = &["deleted_at", "is_deleted", "deleted", "del"];

/// The config, with every list of fields in the order of the table's columns.
#[derive(Serialize)]
pub(crate) struct Draft {
    data_dir: &'static str,
    http: &'static str,
    pub(crate) indexes: BTreeMap<String, Index>,
}

#[derive(Serialize)]
pub(crate) struct Index {
    fields: FieldList,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Value>,
}

fn first<'a>(cols: &'a [TableColumn], names: &[&str]) -> Option<&'a TableColumn> {
    names.iter().find_map(|n| cols.iter().find(|c| c.name.eq_ignore_ascii_case(n)))
}

/// Suggests settings for one table, and names the columns that it leaves out. `None` when it has no
/// single-column key or no title.
fn suggest(table: &str, cols: &[TableColumn]) -> Option<(Index, Vec<String>)> {
    let mut keys = cols.iter().filter(|c| c.primary_key);
    let (Some(id), None) = (keys.next(), keys.next()) else {
        return None;
    };
    let title = &first(cols, TITLE).filter(|c| c.kind == ColumnKind::Text)?.name;
    let customer = first(cols, CUSTOMER).filter(|c| c.kind == ColumnKind::Number);
    let deleted = first(cols, DELETED).map(|c| &c.name);
    let is_one_of = |c: &TableColumn, names: &[&str]| {
        names.iter().any(|name| c.name.eq_ignore_ascii_case(name))
    };
    let word = |c: &TableColumn| {
        let is_text = c.kind == ColumnKind::Text;
        Some(match () {
            () if c.primary_key && c.kind == ColumnKind::Number => "id",
            () if c.primary_key && *title == c.name => "text_id title",
            () if c.primary_key => "text_id",
            () if deleted == Some(&c.name) => return None,
            () if *title == c.name => "title",
            () if customer.is_some_and(|customer| customer.name == c.name) => "customer",
            () if is_text && is_one_of(c, CODE) => "code",
            () if is_text && is_one_of(c, TEXT) => "text",
            () if is_one_of(c, FILTER) => "filter",
            () if is_one_of(c, TIME) && c.kind == ColumnKind::Number => "number",
            () if is_one_of(c, TIME) => "date",
            () => return None,
        })
    };
    let unused = cols.iter().filter(|c| word(c).is_none() && deleted != Some(&c.name));
    let unused = unused.map(|c| c.name.clone()).collect();
    let fields = cols.iter().filter_map(|c| Some((c.name.as_str(), word(c)?)));
    let mut source = json!({"url": "$DATABASE_URL", "table": table});
    if let Some(deleted) = deleted.filter(|name| **name != id.name) {
        source["soft_delete"] = json!(deleted);
    }
    Some((Index { fields: FieldList::new(fields).ok()?, source: Some(source) }, unused))
}

fn index_name(table: &str) -> String {
    let clean: String =
        table.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    clean.chars().take(64).collect()
}

/// Builds a starter config. Notes about each table go to stderr.
pub(crate) fn draft(db: Option<&Database>, only: &[String]) -> io::Result<Draft> {
    let mut indexes = BTreeMap::new();
    if let Some(db) = db {
        for ((schema, table), cols) in db.list_tables()? {
            let full = format!("{schema}.{table}");
            let wanted = |t: &String| *t == table || *t == full;
            if !only.is_empty() && !only.iter().any(wanted) {
                continue;
            }
            // The connection's own schema is implied, so leave it out.
            let implied = matches!(db, Database::Mysql(_)) || schema == "public";
            let shown = if implied { table.clone() } else { full };
            let Some((index, unused)) = suggest(&shown, &cols) else {
                talonsearch_core::log!(
                    "skipped {shown}: it needs a one-column primary key and a title or name column"
                );
                continue;
            };
            if !unused.is_empty() {
                talonsearch_core::log!("{shown}: not included: {}", unused.join(", "));
            }
            let mut name = index_name(&table);
            if indexes.contains_key(&name) {
                name = index_name(&format!("{schema}_{table}"));
            }
            indexes.insert(name, index);
        }
    }
    if indexes.is_empty() {
        let words = [("id", "id"), ("title", "title"), ("body", "text"), ("url", "keep")];
        let fields = FieldList::new(words).map_err(io::Error::other)?;
        indexes.insert("articles".into(), Index { fields, source: None });
    }
    Ok(Draft { data_dir: "./talonsearch-data", http: "127.0.0.1:7700", indexes })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(name: &str, kind: ColumnKind, primary_key: bool) -> TableColumn {
        TableColumn { name: name.into(), kind, primary_key }
    }

    #[test]
    fn suggests_a_mapping_and_reports_the_rest() {
        let cols = [
            col("id", ColumnKind::Text, true),
            col("name", ColumnKind::Text, false),
            col("summary", ColumnKind::Text, false),
            col("description", ColumnKind::Text, false),
            col("account_id", ColumnKind::Number, false),
            col("org_id", ColumnKind::Text, false),
            col("deleted_at", ColumnKind::Text, false),
            col("password_hash", ColumnKind::Text, false),
            col("created_at", ColumnKind::Text, false),
        ];
        let (index, unused) = suggest("products", &cols).unwrap();
        assert_eq!(
            serde_json::to_string(&index).unwrap(),
            r#"{"fields":{"id":"text_id","name":"title","summary":"text","description":"text","account_id":"customer","created_at":"date"},"source":{"soft_delete":"deleted_at","table":"products","url":"$DATABASE_URL"}}"#
        );
        assert_eq!(unused, ["org_id", "password_hash"]);
        let (index, _) = suggest("topics", &[col("name", ColumnKind::Text, true)]).unwrap();
        assert_eq!(serde_json::to_value(&index.fields).unwrap(), json!({"name": "text_id title"}));
        assert!(suggest("joins", &[col("a", ColumnKind::Number, true)]).is_none());
    }
}
