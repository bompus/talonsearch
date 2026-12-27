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
    /// Lists as PostgreSQL writes them, such as `{red,"dark blue"}`.
    TextList,
    NumberList,
    BoolList,
    /// A field to filter by. MariaDB has JSON as text, so a list there looks like one of JSON.
    TextOrList,
}

/// The texts in a PostgreSQL array, those of inner arrays one after another. `None` when it is none.
fn list_items(text: &str) -> Option<Vec<Option<String>>> {
    // One whose numbers do not start with 1 says so before it: `[0:1]={a,b}`.
    let text = if text.starts_with('[') { text.split_once('=')?.1 } else { text };
    let (mut items, mut depth, mut chars) = (Vec::new(), 0usize, text.chars().peekable());
    while let Some(c) = chars.next() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return chars.next().is_none().then_some(items);
                }
            }
            _ if depth == 0 => return None,
            ',' => {}
            '"' => {
                let mut item = String::new();
                loop {
                    match chars.next()? {
                        '"' => break,
                        '\\' => item.push(chars.next()?),
                        c => item.push(c),
                    }
                }
                items.push(Some(item));
            }
            c => {
                let mut item = String::from(c);
                while let Some(c) = chars.next_if(|c| !matches!(c, ',' | '}')) {
                    item.push(if c == '\\' { chars.next()? } else { c });
                }
                // Between quotes it is a text like any other.
                items.push((item != "NULL").then_some(item));
            }
        }
    }
    None
}

impl ColumnKind {
    fn value(self, text: &str) -> Value {
        let json = |text| -> Option<Value> { serde_json::from_str(&with_all_digits(text)).ok() };
        let parsed = match self {
            Self::Text => None,
            Self::Bool => match text {
                "t" | "true" | "1" => Some(Value::Bool(true)),
                "f" | "false" | "0" => Some(Value::Bool(false)),
                _ => None,
            },
            Self::Number => {
                // A database keeps more digits than a number here. As text they stay.
                let is_kept = |_: &Value| changed_number(text.as_bytes()).is_none();
                serde_json::from_str(text).ok().filter(Value::is_number).filter(is_kept)
            }
            Self::TextOrList if !text.starts_with('[') => None,
            Self::TextOrList => json(text).filter(Value::is_array),
            Self::Json => json(text),
            Self::TextList => Self::Text.list(text),
            Self::NumberList => Self::Number.list(text),
            Self::BoolList => Self::Bool.list(text),
        };
        parsed.unwrap_or_else(|| Value::String(text.to_owned()))
    }

    fn list(self, text: &str) -> Option<Value> {
        let item = |item: Option<String>| item.map_or(Value::Null, |item| self.value(&item));
        Some(list_items(text)?.into_iter().map(item).collect())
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
                    let kind = match have[i].kind {
                        _ if as_text => ColumnKind::Text,
                        ColumnKind::Text if self.mapper.is_filter(name) => ColumnKind::TextOrList,
                        kind => kind,
                    };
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
    use talonsearch_core::IndexSchema;

    #[test]
    fn a_list_of_postgresql_becomes_one_of_json() {
        for (kind, text, wanted) in [
            (ColumnKind::TextList, r"{}", "[]"),
            (
                ColumnKind::TextList,
                r#"{red,"dark blue","a\"b\\c","NULL",NULL,""}"#,
                r#"["red","dark blue","a\"b\\c","NULL",null,""]"#,
            ),
            (ColumnKind::TextList, r#"[0:1]={"a,b","{c}"}"#, r#"["a,b","{c}"]"#),
            (ColumnKind::TextList, r"{{a,b},{c,d}}", r#"["a","b","c","d"]"#),
            (ColumnKind::TextList, r"{ä,2026-03-01}", r#"["ä","2026-03-01"]"#),
            (ColumnKind::NumberList, r"{1,2.50,NULL}", "[1,2.50,null]"),
            (ColumnKind::BoolList, r"{t,f}", "[true,false]"),
            // A long number is one of the texts, and by itself becomes one in a list of numbers.
            (
                ColumnKind::TextList,
                "{9400111899223197428490,shipped}",
                r#"["9400111899223197428490","shipped"]"#,
            ),
            (ColumnKind::NumberList, "{1,18446744073709551617}", r#"[1,"18446744073709551617"]"#),
            // What is no list stays a text.
            (ColumnKind::TextList, r"{a", r#""{a""#),
            (ColumnKind::TextList, r"plain", r#""plain""#),
        ] {
            let wanted: Value = serde_json::from_str(wanted).unwrap();
            assert_eq!(kind.value(text), wanted, "{text}");
        }
    }

    /// Own fields are read from a table as every other field, in the kinds that databases have.
    #[test]
    fn own_fields_of_a_row_are_read_by_their_kind() {
        let schema = r#"{"filters": {"price": "number", "tags": "text", "sold_at": "date", "sale": "boolean"}}"#;
        let schema: IndexSchema = serde_json::from_str(schema).unwrap();
        let reader = RowReader::for_index(&Arc::new(DocMapper::new(&schema)), None);
        let column = |(name, kind): (&str, ColumnKind)| Column { name: name.to_owned(), kind };
        let columns = [
            ("id", ColumnKind::Number),
            ("price", ColumnKind::Number),
            ("tags", ColumnKind::TextList),
            ("sold_at", ColumnKind::Text),
            ("sale", ColumnKind::Bool),
        ]
        .map(column);
        let layout = reader.layout("t", &columns, false).unwrap();
        let read = |row: [Option<&str>; 5]| {
            let doc = reader.read_doc(&layout, |i| row[i].map(|v| Cow::Owned(v.to_owned())));
            doc.map(|doc| doc.extra).map_err(|e| e.to_string())
        };
        assert_eq!(
            read([
                Some("7"),
                Some("19.90"),
                Some("{a,b}"),
                Some("2026-03-01 09:30:00.123456+00"),
                Some("t")
            ])
            .unwrap(),
            r#"{"price":19.9,"sale":true,"sold_at":"2026-03-01 09:30:00.123456+00","tags":["a","b"]}"#
        );
        let mut as_text = columns.clone();
        as_text[2].kind = ColumnKind::Text;
        let layout_of_text = reader.layout("t", &as_text, false).unwrap();
        for (given, wanted) in
            [(r#"["a","b"]"#, r#"["a","b"]"#), ("[a", r#""[a""#), ("a", r#""a""#)]
        {
            let row = ["7", "1", given, "2026-03-01", "0"];
            let doc = reader.read_doc(&layout_of_text, |i| Some(Cow::Borrowed(row[i]))).unwrap();
            assert!(doc.extra.contains(&format!(r#""tags":{wanted}"#)), "{}", doc.extra);
        }
        // MySQL has this date for none.
        read([Some("7"), None, None, Some("0000-00-00 00:00:00"), Some("0")]).unwrap();
        let wrong = read([Some("7"), None, None, Some("infinity"), None]).unwrap_err();
        assert!(wrong.contains("row \"7\": `sold_at` must be a date"), "{wrong}");
        assert!(reader
            .layout("t", &columns[..2], false)
            .unwrap_err()
            .to_string()
            .contains("no column `tags`"));
    }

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
