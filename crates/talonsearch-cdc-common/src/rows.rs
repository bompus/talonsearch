//! Turns database rows into documents through the target index's field mapping.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::io;
use std::sync::Arc;
use talonsearch_core::{
    DocInput, DocMapper, DocPatch, DocRef, FieldMap, IndexSchema, Sources, TalonEngine,
};

/// One source table (`schema.table`) and the index it feeds.
///
/// Name the columns here with `*_col`, or leave them all out to use the `fields` and `stored` of
/// the index schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableMapping {
    pub schema: String,
    pub table: String,
    #[serde(default)]
    pub id_col: Option<String>,
    #[serde(default)]
    pub title_col: Option<String>,
    #[serde(default)]
    pub code_col: Option<String>,
    #[serde(default)]
    pub body_col: Option<String>,
    #[serde(default)]
    pub tenant_id_col: Option<String>,
    #[serde(default)]
    pub category_col: Option<String>,
    #[serde(default)]
    pub status_col: Option<String>,
    #[serde(default)]
    pub year_col: Option<String>,
    /// MySQL only: ordered column list, for servers where neither `INFORMATION_SCHEMA` nor
    /// `binlog_row_metadata=FULL` supplies column names.
    #[serde(default)]
    pub columns: Option<Vec<String>>,
    /// Index directory for this table (relative to `--index-dir` or absolute), so tables with
    /// overlapping primary keys stay apart.
    #[serde(default)]
    pub index_dir: Option<String>,
    /// Schema used when this table's index directory is created.
    #[serde(default)]
    pub index_schema: Option<IndexSchema>,
    /// SQL predicate for the initial copy only: `WHERE (<expr>)`.
    #[serde(default)]
    pub backfill_where: Option<String>,
    /// Column marking a deleted row. Such rows are skipped, and removed when they change.
    #[serde(default)]
    pub soft_delete_col: Option<String>,
    /// Value that means deleted. With `*_col` names the default is the database's own "true"
    /// (`t` or `1`); otherwise any value except NULL, empty, and the usual ways to write "no".
    #[serde(default)]
    pub soft_delete_value: Option<String>,
}

/// How a column's text form becomes JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Text,
    Number,
    Bool,
    Json,
}

impl ColumnKind {
    fn value(self, text: &str) -> Value {
        let parsed = match self {
            Self::Text => None,
            Self::Bool => match text {
                "t" | "true" | "1" => Some(Value::Bool(true)),
                "f" | "false" | "0" => Some(Value::Bool(false)),
                _ => None,
            },
            Self::Number => serde_json::from_str(text).ok().filter(Value::is_number),
            Self::Json => serde_json::from_str(text).ok(),
        };
        parsed.unwrap_or_else(|| Value::String(text.to_owned()))
    }
}

/// A result-set or table column.
#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub kind: ColumnKind,
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// Reads documents from rows of one table or query.
#[derive(Debug, Clone)]
pub struct RowReader {
    mapper: Arc<DocMapper>,
    /// `(column, required)`.
    wanted: Vec<(String, bool)>,
    /// Columns named with `*_col` keep their text form, as the database prints it.
    text_only: bool,
    soft_delete_col: Option<String>,
    soft_delete_value: Option<String>,
}

/// Positions of a `RowReader`'s columns inside one row layout.
#[derive(Debug, Clone)]
pub struct RowLayout {
    id: usize,
    cols: Vec<(usize, Column)>,
    soft_delete: Option<usize>,
}

impl RowLayout {
    /// Position of the ID column.
    pub const fn id_index(&self) -> usize {
        self.id
    }
}

impl RowReader {
    /// Reads rows in the shape described by the index's own schema.
    pub fn for_index(mapper: &Arc<DocMapper>, soft_delete_col: Option<String>) -> Self {
        Self {
            mapper: Arc::clone(mapper),
            wanted: mapper.source_columns(),
            text_only: false,
            soft_delete_col,
            soft_delete_value: None,
        }
    }

    /// `true_text` is how this database prints a true boolean.
    pub fn for_table(m: &TableMapping, engine: &TalonEngine, true_text: &str) -> io::Result<Self> {
        let source = |c: &Option<String>| Sources(c.iter().cloned().collect());
        let fields = FieldMap {
            id: source(&m.id_col),
            title: source(&m.title_col),
            code: source(&m.code_col),
            body: source(&m.body_col),
            tenant_id: source(&m.tenant_id_col),
            category: source(&m.category_col),
            status: source(&m.status_col),
            year: source(&m.year_col),
        };
        let mut reader = Self::for_index(engine.mapper(), m.soft_delete_col.clone());
        reader.soft_delete_value.clone_from(&m.soft_delete_value);
        if fields.is_empty() {
            return Ok(reader);
        }
        if m.id_col.is_none() || m.title_col.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("mapping for {}.{} needs both `id_col` and `title_col`", m.schema, m.table),
            ));
        }
        let mut wanted: Vec<(String, bool)> = Vec::new();
        for s in [
            &fields.id,
            &fields.title,
            &fields.code,
            &fields.body,
            &fields.tenant_id,
            &fields.category,
            &fields.status,
            &fields.year,
        ] {
            for name in &s.0 {
                if !wanted.iter().any(|(n, _)| n == name) {
                    wanted.push((name.clone(), true));
                }
            }
        }
        let own = engine.schema();
        let html = [
            ("title", &own.fields.title, &fields.title),
            ("code", &own.fields.code, &fields.code),
            ("body", &own.fields.body, &fields.body),
        ]
        .into_iter()
        .filter(|(name, src, _)| {
            own.html.iter().any(|h| src.0.contains(h) || (src.is_empty() && h == name))
        })
        .flat_map(|(_, _, columns)| columns.0.clone())
        .collect();
        let schema = IndexSchema { fields, html, id_type: own.id_type, ..IndexSchema::default() };
        reader.mapper = Arc::new(DocMapper::new(&schema));
        reader.wanted = wanted;
        reader.text_only = true;
        reader.soft_delete_value.get_or_insert_with(|| true_text.to_owned());
        Ok(reader)
    }

    /// Column names to select from a table that has `have`, in a stable order.
    pub fn select_list(
        &self,
        label: &str,
        have: &[Column],
        ignore_case: bool,
    ) -> io::Result<Vec<Column>> {
        let layout = self.layout(label, have, ignore_case)?;
        let mut out: Vec<Column> = layout.cols.into_iter().map(|(_, c)| c).collect();
        if let Some(i) = layout.soft_delete {
            if !out.iter().any(|c| c.name == have[i].name) {
                out.push(have[i].clone());
            }
        }
        Ok(out)
    }

    /// Name of the ID column.
    pub fn id_name(&self) -> &str {
        self.mapper.id_name()
    }

    /// Finds this reader's columns in a row layout. `label` names the table or query in errors.
    pub fn layout(&self, label: &str, have: &[Column], ignore_case: bool) -> io::Result<RowLayout> {
        let find = |name: &str| {
            have.iter().position(|c| {
                if ignore_case {
                    c.name.eq_ignore_ascii_case(name)
                } else {
                    c.name == name
                }
            })
        };
        let missing = |name: &str| {
            let names: Vec<&str> = have.iter().map(|c| c.name.as_str()).collect();
            invalid(format!("{label} has no column `{name}` (it has {})", names.join(", ")))
        };
        let mut cols = Vec::with_capacity(self.wanted.len());
        for (name, required) in &self.wanted {
            match find(name) {
                Some(i) => {
                    // An ID keeps its exact text, which deletes and updates arrive with.
                    let as_text = self.text_only || name == self.mapper.id_name();
                    let kind = if as_text { ColumnKind::Text } else { have[i].kind };
                    cols.push((i, Column { name: name.clone(), kind }));
                }
                None if *required => return Err(missing(name)),
                None => {}
            }
        }
        let id_name = self.mapper.id_name();
        let soft_delete = match &self.soft_delete_col {
            Some(c) => Some(find(c).ok_or_else(|| missing(c))?),
            None => None,
        };
        Ok(RowLayout { id: find(id_name).ok_or_else(|| missing(id_name))?, cols, soft_delete })
    }

    /// `true` when the row is marked deleted. `cell` returns a column's text, or `None` for NULL.
    pub fn is_deleted<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> bool {
        let Some(v) = layout.soft_delete.and_then(cell) else {
            return false;
        };
        self.soft_delete_value.as_ref().map_or_else(
            || {
                let no = ["", "0", "f", "n", "no", "false"];
                !no.iter().any(|w| v.eq_ignore_ascii_case(w)) && !v.starts_with("0000-00-00")
            },
            |want| v == want.as_str(),
        )
    }

    /// The document a row stands for.
    pub fn read_id<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> io::Result<DocRef> {
        cell(layout.id)
            .ok_or_else(|| format!("row has no `{}`", self.mapper.id_name()))
            .and_then(|s| self.mapper.parse_ref(&Value::String(s.into_owned())))
            .map_err(invalid)
    }

    fn row_map<'a>(
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
        skip: impl Fn(usize) -> bool,
    ) -> Map<String, Value> {
        layout
            .cols
            .iter()
            .filter(|(i, _)| !skip(*i))
            .map(|(i, c)| (c.name.clone(), cell(*i).map_or(Value::Null, |t| c.kind.value(&t))))
            .collect()
    }

    pub fn read_doc<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>>,
    ) -> io::Result<DocInput> {
        let row = Self::row_map(layout, cell, |_| false);
        self.mapper.read_doc(&row).map_err(|e| {
            invalid(format!("row {}: {e}", row.get(self.mapper.id_name()).unwrap_or(&Value::Null)))
        })
    }

    /// `true` when any column this reader uses satisfies `f`.
    pub fn any_column(&self, layout: &RowLayout, f: impl Fn(usize) -> bool) -> bool {
        layout.cols.iter().any(|(i, _)| f(*i))
    }

    /// Builds a document from a row in which some columns are `unchanged` and not sent, keeping
    /// their values from `prev`.
    pub fn read_partial<'a>(
        &self,
        layout: &RowLayout,
        cell: impl Fn(usize) -> Option<Cow<'a, str>> + Copy,
        unchanged: impl Fn(usize) -> bool,
        prev: &DocInput,
    ) -> io::Result<DocInput> {
        let row = Self::row_map(layout, cell, unchanged);
        let id = row.get(self.mapper.id_name()).cloned().unwrap_or(Value::Null);
        let (new_id, key) = self.mapper.parse_id(&id).map_err(invalid)?;
        let patch = DocPatch { id: new_id, key, fields: row };
        let mut doc = prev.clone();
        self.mapper
            .apply_patch(&mut doc, &patch.fields)
            .map_err(|e| invalid(format!("row {id}: {e}")))?;
        doc.id = patch.id;
        doc.key = patch.key;
        Ok(doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_column_named_in_the_mapping_is_html_when_its_field_is() {
        let dir = std::env::temp_dir().join(format!("talon_cdc_html_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let schema = serde_json::from_str(r#"{"html": ["body"]}"#).unwrap();
        let engine = TalonEngine::create_empty(&dir, schema).unwrap();
        let name = |n: &str| Some(n.to_owned());
        let table = TableMapping {
            id_col: name("post_id"),
            title_col: name("post_title"),
            body_col: name("post_content"),
            ..TableMapping::default()
        };
        let column = |name: &str| Column { name: name.to_owned(), kind: ColumnKind::Text };
        let columns = ["post_id", "post_title", "post_content"].map(column);
        let reader = RowReader::for_table(&table, &engine, "t").unwrap();
        let layout = reader.layout("posts", &columns, false).unwrap();
        let row = ["7", "<b>", "<p>a</p>b"];
        let doc = reader.read_doc(&layout, |i| Some(Cow::Borrowed(row[i]))).unwrap();
        assert_eq!((doc.id, doc.title.as_str(), doc.body.as_str()), (7, "<b>", "a b"));
        drop(engine);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
