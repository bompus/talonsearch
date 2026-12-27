//! Turns database rows into documents through the target index's field mapping.

use serde_json::{Map, Value};
use std::borrow::Cow;
use std::io;
use std::sync::Arc;
use talonsearch_core::{changed_number, with_all_digits, DocInput, DocMapper, DocPatch, DocRef};

/// One followed table (`schema.table`).
#[derive(Debug, Clone, Default)]
pub struct TableMapping {
    pub schema: String,
    pub table: String,
    /// Column marking a deleted row. Such rows are skipped, and removed when they change. Any value does,
    /// except NULL, empty, and the usual ways to write "no".
    pub soft_delete_col: Option<String>,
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
            // A database keeps more digits than a number here. As text they stay.
            Self::Json => {
                return serde_json::from_str(&with_all_digits(text)).unwrap_or_else(|_| text.into())
            }
        };
        let is_kept = |_: &Value| changed_number(text.as_bytes()).is_none();
        parsed.filter(is_kept).unwrap_or_else(|| Value::String(text.to_owned()))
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
    soft_delete_col: Option<String>,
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
        Self { mapper: Arc::clone(mapper), wanted: mapper.source_columns(), soft_delete_col }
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
                    let as_text = name == self.mapper.id_name();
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
        let no = ["", "0", "f", "n", "no", "false"];
        !no.iter().any(|w| v.eq_ignore_ascii_case(w)) && !v.starts_with("0000-00-00")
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
    use serde_json::json;

    /// What a database sends becomes the number that it has, or stays a text for the index to refuse.
    #[test]
    fn a_number_of_a_database_never_becomes_another_one() {
        for limit in [1u128 << 53, 1 << 63, 1 << 64, 1 << 127] {
            for whole in [limit - 1, limit, limit + 1] {
                for text in [whole.to_string(), format!("-{whole}"), format!("{whole}.0")] {
                    for (kind, given) in [
                        (ColumnKind::Number, text.clone()),
                        (ColumnKind::Json, text.clone()),
                        (ColumnKind::Json, format!("[{text}]")),
                    ] {
                        let value = kind.value(&given);
                        let value = value.get(0).unwrap_or(&value);
                        let is_same = match value {
                            Value::Number(n) if n.is_f64() => {
                                format!("{:.0}", n.as_f64().unwrap()) == text.trim_end_matches(".0")
                            }
                            Value::Number(n) => n.to_string() == text,
                            other => other.as_str() == Some(&text),
                        };
                        assert!(is_same, "{given}: {value}");
                    }
                }
            }
        }
    }

    #[test]
    fn numbers_with_more_digits_than_a_float_stay_as_they_are() {
        let long = "18446744073709551617";
        for kind in [ColumnKind::Number, ColumnKind::Json] {
            assert_eq!(kind.value(long), Value::from(long));
            assert_eq!(kind.value("18446744073709551616"), Value::from(2f64.powi(64)));
            assert_eq!(kind.value("18446744073709551615"), Value::from(u64::MAX));
        }
        // Only the number itself becomes a text.
        let read = |json: &str| ColumnKind::Json.value(json);
        assert_eq!(read(&format!("[\"sale\", {long}, 1]")), json!(["sale", long, 1]));
        let nested = format!(r#"{{"a \" {long}": {{"b": [-{long}, null]}}, "c": "{long}"}}"#);
        let name = format!("a \" {long}");
        assert_eq!(read(&nested), json!({ name: { "b": [format!("-{long}"), null] }, "c": long }));
        assert_eq!(read("not JSON"), json!("not JSON"));
    }
}
