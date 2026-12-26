//! Drafts a `talonsearch.json` from the tables in a database.

use crate::db::{Database, TableColumn};
use serde_json::{json, Map, Value};
use std::io;
use talonsearch_cdc_common::ColumnKind;

const TITLE: &[&str] =
    &["title", "name", "display_name", "full_name", "subject", "headline", "heading", "label"];
const CODE: &[&str] = &["slug", "sku", "code", "handle", "username", "email", "path"];
const BODY: &[&str] = &[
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
const TENANT: &[&str] = &[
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
const CATEGORY: &[&str] = &["category", "type", "kind"];
const STATUS: &[&str] = &["status", "state"];
const YEAR: &[&str] = &["year", "published_at", "published_on", "created_at", "created_on"];
const DELETED: &[&str] = &["deleted_at", "is_deleted", "deleted", "del"];

fn first<'a>(cols: &'a [TableColumn], names: &[&str]) -> Option<&'a TableColumn> {
    names.iter().find_map(|n| cols.iter().find(|c| c.name.eq_ignore_ascii_case(n)))
}

/// Suggests settings for one table, or `None` when it has no single-column key or no title.
fn suggest(table: &str, cols: &[TableColumn]) -> Option<(Value, Vec<String>)> {
    let mut keys = cols.iter().filter(|c| c.primary_key);
    let (Some(id), None) = (keys.next(), keys.next()) else {
        return None;
    };
    let title = first(cols, TITLE).filter(|c| c.kind == ColumnKind::Text)?;
    let mut fields = Map::new();
    let mut used = vec![id.name.clone(), title.name.clone()];
    fields.insert("id".into(), json!(id.name));
    fields.insert("title".into(), json!(title.name));
    let body: Vec<&TableColumn> = BODY
        .iter()
        .filter_map(|n| first(cols, &[n]))
        .filter(|c| c.kind == ColumnKind::Text)
        .collect();
    if let [one] = body.as_slice() {
        fields.insert("body".into(), json!(one.name));
    } else if !body.is_empty() {
        fields.insert("body".into(), body.iter().map(|c| json!(c.name)).collect());
    }
    used.extend(body.iter().map(|c| c.name.clone()));
    for (slot, names, number_only) in [
        ("code", CODE, false),
        ("tenant_id", TENANT, true),
        ("category", CATEGORY, false),
        ("status", STATUS, false),
        ("year", YEAR, false),
    ] {
        if let Some(c) = first(cols, names) {
            if (!number_only || c.kind == ColumnKind::Number) && !used.contains(&c.name) {
                fields.insert(slot.into(), json!(c.name));
                used.push(c.name.clone());
            }
        }
    }
    let mut source = Map::new();
    source.insert("url".into(), json!("$DATABASE_URL"));
    source.insert("table".into(), json!(table));
    if let Some(c) = first(cols, DELETED) {
        source.insert("soft_delete".into(), json!(c.name));
        used.push(c.name.clone());
    }
    let mut index = Map::new();
    index.insert("fields".into(), Value::Object(fields));
    if id.kind != ColumnKind::Number {
        index.insert("id_type".into(), json!("string"));
    }
    index.insert("source".into(), Value::Object(source));
    let unused = cols.iter().map(|c| c.name.clone()).filter(|n| !used.contains(n)).collect();
    Some((Value::Object(index), unused))
}

fn index_name(table: &str) -> String {
    let clean: String =
        table.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    clean.chars().take(64).collect()
}

/// Builds a starter config. Notes about each table go to stderr.
pub(crate) fn draft(db: Option<&Database>, only: &[String]) -> io::Result<Value> {
    let mut indexes = Map::new();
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
        indexes.insert(
            "articles".into(),
            json!({"stemmer": "english", "fields": {"title": "title", "body": "body"}, "stored": ["url"]}),
        );
    }
    Ok(json!({"data_dir": "./talonsearch-data", "http": "127.0.0.1:7700", "indexes": indexes}))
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
        ];
        let (index, unused) = suggest("products", &cols).unwrap();
        assert_eq!(
            index,
            json!({
                "fields": {"id": "id", "title": "name", "body": ["description", "summary"], "tenant_id": "account_id"},
                "id_type": "string",
                "source": {"url": "$DATABASE_URL", "table": "products", "soft_delete": "deleted_at"}
            })
        );
        assert_eq!(unused, ["org_id", "password_hash"]);
        assert!(suggest("joins", &[col("a", ColumnKind::Number, true)]).is_none());
    }
}
